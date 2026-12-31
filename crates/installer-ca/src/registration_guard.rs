//! Self-healing of the shell registration.
//!
//! Windows feature updates rebuild `HKLM\SOFTWARE\Classes\SystemFileAssociations`
//! and drop third-party extensions' entries, while files, CLSIDs and scheduled
//! tasks survive. Explorer then never loads our DLL, so the DLL cannot repair
//! itself. A SYSTEM scheduled task runs this check at startup and at logon.
//!
//! Invariants:
//!   - Writes a value only when it is missing or empty. A handler that another
//!     product put in the same slot is left alone.
//!   - Restores a format only when its MSI feature is installed, so formats the
//!     user deselected stay off, and nothing is written after an uninstall.
//!   - The values must equal the MSI Registry table (checked by test-msi.ps1).

use std::error::Error;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::ApplicationInstallationAndServicing::{
    MsiEnumRelatedProductsW, MsiQueryFeatureStateW, INSTALLSTATE_LOCAL,
};
use windows::Win32::System::Registry::{
    RegGetValueW, RegSetKeyValueW, HKEY_LOCAL_MACHINE, REG_SZ, RRF_RT_REG_SZ,
};

/// Must match the Package UpgradeCode in ai-psd-thumbnails.wxs.
const UPGRADE_CODE: &str = "{F4B5BFA4-F277-4D9A-B8C2-7EF38B0357B9}";
const TASK_NAME: &str = "ai-psd-thumbnails registration guard";

const CLSID_THUMB: &str = "{90E3822E-5F70-40BF-884E-77544797AD41}";
const CLSID_PREVIEW: &str = "{2CFC1F9E-0B23-48C3-AE46-29025209D0D4}";
const SHELLEX_THUMB: &str = "{e357fccd-a995-4576-b01f-234630154e96}";
const SHELLEX_PREVIEW: &str = "{8895b1c6-b41f-4c1c-a562-0d564250836f}";
const PREVHOST_APPID: &str = "{6d2b5079-2f0b-48dd-ab7f-97cec514d30b}";
const PREVIEW_NAME: &str = "ai-psd-thumbnails Preview";
const PREVIEW_HANDLERS: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\PreviewHandlers";

/// MSI format features; `.pdf` is thumbnail-only.
const FORMATS: &[(&str, bool)] = &[
    ("ai", true),
    ("psd", true),
    ("psb", true),
    ("eps", true),
    ("svg", true),
    ("pdf", false),
];

struct Entry {
    feature: String,
    /// Path below HKLM.
    key: String,
    /// Empty = default value.
    name: &'static str,
    value: String,
}

fn entries(dll: &str) -> Vec<Entry> {
    let mut out = Vec::new();
    let mut add = |feature: &str, key: String, name: &'static str, value: &str| {
        out.push(Entry { feature: feature.into(), key, name, value: value.into() })
    };
    for clsid in [CLSID_THUMB, CLSID_PREVIEW] {
        let key = format!(r"SOFTWARE\Classes\CLSID\{clsid}\InprocServer32");
        add("Complete", key.clone(), "", dll);
        add("Complete", key, "ThreadingModel", "Apartment");
    }
    let preview = format!(r"SOFTWARE\Classes\CLSID\{CLSID_PREVIEW}");
    add("Complete", preview.clone(), "AppID", PREVHOST_APPID);
    add("Complete", preview, "", PREVIEW_NAME);
    add("Complete", PREVIEW_HANDLERS.into(), CLSID_PREVIEW, PREVIEW_NAME);

    for (ext, has_preview) in FORMATS {
        let feature = format!("Handler_{}", ext.to_uppercase());
        let base = format!(r"SOFTWARE\Classes\SystemFileAssociations\.{ext}");
        add(&feature, format!(r"{base}\ShellEx\{SHELLEX_THUMB}"), "", CLSID_THUMB);
        if *has_preview {
            add(&feature, format!(r"{base}\shellex\{SHELLEX_PREVIEW}"), "", CLSID_PREVIEW);
        }
    }
    out
}

/// Prints `feature|key|name|value` rows so test-msi.ps1 can compare with the MSI.
pub fn list() {
    for e in entries("[INSTALLFOLDER]thumb_viewer.dll") {
        println!("{}|{}|{}|{}", e.feature, e.key, e.name, e.value);
    }
}

/// Writes back the entries that are missing.
pub fn restore() -> Result<(), Box<dyn Error>> {
    let Some(product) = installed_product() else {
        println!("restore-registration: product not installed, nothing to do");
        return Ok(());
    };
    let dll = std::env::current_exe()?.with_file_name("thumb_viewer.dll");
    if !dll.is_file() {
        return Err(format!("{} not found", dll.display()).into());
    }
    let dll = dll.to_str().ok_or("install path is not valid Unicode")?;

    let mut failures = Vec::new();
    for e in entries(dll) {
        let result = is_missing(&e).and_then(|missing| {
            if missing && feature_installed(&product, &e.feature) {
                write(&e)?;
                println!("restore-registration: restored {} [{}]", e.key, e.name);
            }
            Ok(())
        });
        // One unwritable key must not keep the other formats broken.
        if let Err(err) = result {
            failures.push(format!("{}: {err}", e.key));
        }
    }
    if failures.is_empty() { Ok(()) } else { Err(failures.join("; ").into()) }
}

/// Registers the startup/logon task that runs `<exe> restore-registration`.
pub fn install_task(exe: &Path) -> Result<(), Box<dyn Error>> {
    let command = exe.to_str().ok_or("install path is not valid Unicode")?;
    // An XML definition is required: `schtasks /create` switches allow only one
    // trigger and leave the task disabled on battery power.
    let xml: Vec<u8> = std::iter::once(0xFEFF)
        .chain(task_xml(command).encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect();
    // Beside the exe in Program Files, so only administrators can alter it.
    let xml_path = exe.with_extension("task.xml");
    std::fs::write(&xml_path, xml)?;
    let result = schtasks(&["/create", "/f", "/tn", TASK_NAME, "/xml"], Some(&xml_path));
    let _ = std::fs::remove_file(&xml_path);
    result
}

/// Deletes the task. A task that is already gone is not an error.
pub fn remove_task() -> Result<(), Box<dyn Error>> {
    if schtasks(&["/query", "/tn", TASK_NAME], None).is_err() {
        return Ok(());
    }
    schtasks(&["/delete", "/f", "/tn", TASK_NAME], None)
}

fn task_xml(command: &str) -> String {
    let command = command.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Author>ai-psd-thumbnails</Author>
    <Description>Restores the ai-psd-thumbnails Explorer registration if a Windows update removed it.</Description>
  </RegistrationInfo>
  <Triggers>
    <BootTrigger><Enabled>true</Enabled></BootTrigger>
    <LogonTrigger><Enabled>true</Enabled></LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author"><UserId>S-1-5-18</UserId><RunLevel>HighestAvailable</RunLevel></Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT1M</ExecutionTimeLimit>
  </Settings>
  <Actions Context="Author">
    <Exec><Command>{command}</Command><Arguments>restore-registration</Arguments></Exec>
  </Actions>
</Task>
"#
    )
}

fn schtasks(args: &[&str], path: Option<&Path>) -> Result<(), Box<dyn Error>> {
    let root = std::env::var_os("SystemRoot").ok_or("SystemRoot is not set")?;
    let status = Command::new(PathBuf::from(root).join(r"System32\schtasks.exe"))
        .args(args)
        .args(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status()?;
    if status.success() { Ok(()) } else { Err(format!("schtasks {} failed: {status}", args[0]).into()) }
}

fn installed_product() -> Option<String> {
    let mut code = [0u16; 39]; // GUID in braces + NUL
    let upgrade = wide(UPGRADE_CODE);
    let rc = unsafe {
        MsiEnumRelatedProductsW(PCWSTR(upgrade.as_ptr()), None, 0, PWSTR(code.as_mut_ptr()))
    };
    (rc == ERROR_SUCCESS.0).then(|| String::from_utf16_lossy(&code[..38]))
}

fn feature_installed(product: &str, feature: &str) -> bool {
    let (product, feature) = (wide(product), wide(feature));
    unsafe {
        MsiQueryFeatureStateW(PCWSTR(product.as_ptr()), PCWSTR(feature.as_ptr()))
            == INSTALLSTATE_LOCAL
    }
}

/// True when the value is absent or empty. Any other content counts as present.
fn is_missing(e: &Entry) -> Result<bool, Box<dyn Error>> {
    let (key, name) = (wide(&e.key), wide(e.name));
    let mut bytes = 0u32;
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(key.as_ptr()),
            PCWSTR(name.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut bytes),
        )
    };
    match rc {
        ERROR_SUCCESS => Ok(bytes <= 2), // only the terminating NUL
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Ok(true),
        other => Err(format!("read failed: {other:?}").into()),
    }
}

fn write(e: &Entry) -> Result<(), Box<dyn Error>> {
    let (key, name, value) = (wide(&e.key), wide(e.name), wide(&e.value));
    // Creates the key path when it does not exist.
    let rc = unsafe {
        RegSetKeyValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(key.as_ptr()),
            PCWSTR(name.as_ptr()),
            REG_SZ.0,
            Some(value.as_ptr().cast()),
            (value.len() * 2) as u32,
        )
    };
    if rc == ERROR_SUCCESS { Ok(()) } else { Err(format!("write failed: {rc:?}").into()) }
}

fn wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}
