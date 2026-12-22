//! Starting the daemon at logon on Windows, per user, never as a service
//! (capture needs the interactive session, and a SYSTEM service would be a
//! privilege-escalation target):
//!
//! - `RunKey` (default): a value named after the label under
//!   `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, holding the quoted
//!   program path.
//! - `LogonTask`: a Task Scheduler task for the current user's logon,
//!   `InteractiveToken` and `LeastPrivilege`, registered with `schtasks.exe`
//!   from a task XML file.

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegGetValueW, HKEY, HKEY_CURRENT_USER,
    KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_SZ,
};

use super::util::{current_user_sid, Wide};
use crate::autostart::{Autostart, AutostartError};

/// The per-user Run key.
pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// `CREATE_NO_WINDOW`: no console flashes when schtasks runs.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn check_label(label: &str) -> Result<(), AutostartError> {
    let ok = !label.is_empty()
        && label.len() <= 128
        && label.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    if ok {
        Ok(())
    } else {
        Err(AutostartError::Invalid("the autostart label is not acceptable"))
    }
}

fn check_program(program: &Path) -> Result<(), AutostartError> {
    if !program.is_absolute() || program.to_string_lossy().contains('"') {
        return Err(AutostartError::Invalid("the program must be an absolute path without quotes"));
    }
    Ok(())
}

/// Logon start through a value in the HKCU Run key.
#[derive(Clone, Debug)]
pub struct RunKeyAutostart {
    key: String,
    label: String,
    program: PathBuf,
}

impl RunKeyAutostart {
    /// The real Run key.
    ///
    /// # Errors
    ///
    /// The label or program path is not acceptable.
    pub fn new(label: &str, program: &Path) -> Result<Self, AutostartError> {
        Self::under(RUN_KEY, label, program)
    }

    /// Another HKCU key, for tests (never the real Run key).
    ///
    /// # Errors
    ///
    /// The label or program path is not acceptable.
    pub fn under(key: &str, label: &str, program: &Path) -> Result<Self, AutostartError> {
        check_label(label)?;
        check_program(program)?;
        Ok(Self { key: key.to_owned(), label: label.to_owned(), program: program.to_path_buf() })
    }

    /// The command line stored in the value.
    #[must_use]
    pub fn command(&self) -> String {
        format!("\"{}\"", self.program.display())
    }

    /// The stored value, if any.
    #[must_use]
    pub fn stored(&self) -> Option<String> {
        let key = Wide::new(&self.key)?;
        let value = Wide::new(&self.label)?;
        let mut buffer = vec![0_u16; 4096];
        let mut bytes = u32::try_from(buffer.len() * 2).ok()?;
        // SAFETY: the key and value names outlive the call; `buffer` holds
        // `bytes` writable bytes and Windows writes the size used back.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.pcwstr(),
                value.pcwstr(),
                RRF_RT_REG_SZ,
                None,
                Some(buffer.as_mut_ptr().cast()),
                Some(&raw mut bytes),
            )
        };
        if status != ERROR_SUCCESS {
            return None;
        }
        buffer.truncate((bytes as usize / 2).saturating_sub(1));
        String::from_utf16(&buffer).ok()
    }

    fn open(&self) -> Result<Key, AutostartError> {
        let key = Wide::new(&self.key).ok_or(AutostartError::Invalid("bad key"))?;
        let mut handle = HKEY::default();
        // SAFETY: `key` outlives the call; `handle` receives a key that `Key`
        // closes on drop.
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                key.pcwstr(),
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                None,
                &raw mut handle,
                None,
            )
        };
        if status == ERROR_SUCCESS {
            Ok(Key(handle))
        } else {
            Err(AutostartError::Manager("the Run key could not be opened"))
        }
    }
}

struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: the key was opened by RegCreateKeyExW and is closed once.
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

impl Autostart for RunKeyAutostart {
    fn install(&self) -> Result<(), AutostartError> {
        let key = self.open()?;
        let name = Wide::new(&self.label).ok_or(AutostartError::Invalid("bad label"))?;
        let data = Wide::new(self.command()).ok_or(AutostartError::Invalid("bad program"))?;
        let bytes = data.as_bytes_with_nul();
        // SAFETY: `key` is open with KEY_SET_VALUE; name and data outlive the call.
        let status = unsafe {
            windows::Win32::System::Registry::RegSetValueExW(
                key.0,
                name.pcwstr(),
                None,
                REG_SZ,
                Some(&bytes),
            )
        };
        if status == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(AutostartError::Manager("the Run value could not be written"))
        }
    }

    fn uninstall(&self) -> Result<(), AutostartError> {
        let key = self.open()?;
        let name = Wide::new(&self.label).ok_or(AutostartError::Invalid("bad label"))?;
        // SAFETY: `key` is open with KEY_SET_VALUE; `name` outlives the call.
        let status = unsafe { RegDeleteValueW(key.0, name.pcwstr()) };
        if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(AutostartError::Manager("the Run value could not be removed"))
        }
    }

    fn is_installed(&self) -> bool {
        self.stored().is_some()
    }
}

/// Logon start through a Task Scheduler task for this user.
#[derive(Clone, Debug)]
pub struct LogonTaskAutostart {
    task: String,
    program: PathBuf,
}

impl LogonTaskAutostart {
    /// The task `\<label>`.
    ///
    /// # Errors
    ///
    /// The label or program path is not acceptable.
    pub fn new(label: &str, program: &Path) -> Result<Self, AutostartError> {
        check_label(label)?;
        check_program(program)?;
        Ok(Self { task: format!(r"\{label}"), program: program.to_path_buf() })
    }

    /// The task definition: a logon trigger for this user only, run with the
    /// interactive token and least privilege, no time limit, one instance.
    fn xml(&self, sid: &str) -> String {
        let escape = |text: &str| {
            text.replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
                .replace('"', "&quot;")
        };
        format!(
            r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>Aftersight daemon (per-user)</Description></RegistrationInfo>
  <Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{sid}</UserId></LogonTrigger></Triggers>
  <Principals><Principal id="Author"><UserId>{sid}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <AllowHardTerminate>true</AllowHardTerminate>
    <Enabled>true</Enabled>
  </Settings>
  <Actions Context="Author"><Exec><Command>{}</Command></Exec></Actions>
</Task>
"#,
            escape(&self.program.to_string_lossy())
        )
    }

    fn schtasks(args: &[&std::ffi::OsStr]) -> Result<bool, AutostartError> {
        let system = std::env::var_os("SystemRoot")
            .ok_or(AutostartError::Manager("SystemRoot is not set"))?;
        let status = Command::new(Path::new(&system).join("System32").join("schtasks.exe"))
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .map_err(|_| AutostartError::Manager("schtasks.exe could not be run"))?;
        Ok(status.success())
    }
}

impl Autostart for LogonTaskAutostart {
    fn install(&self) -> Result<(), AutostartError> {
        let sid = current_user_sid()
            .ok_or(AutostartError::Manager("the current user could not be read"))?;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let file = std::env::temp_dir()
            .join(format!("aftersight-task-{}-{nanos}.xml", std::process::id()));
        // schtasks reads UTF-16 LE with a byte-order mark.
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend(self.xml(&sid).encode_utf16().flat_map(u16::to_le_bytes));
        let written = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&file)
            .and_then(|mut out| std::io::Write::write_all(&mut out, &bytes));
        if written.is_err() {
            let _ = std::fs::remove_file(&file);
            return Err(AutostartError::Io("the task file could not be written"));
        }
        let ok = Self::schtasks(&[
            "/Create".as_ref(),
            "/TN".as_ref(),
            self.task.as_ref(),
            "/XML".as_ref(),
            file.as_os_str(),
            "/F".as_ref(),
        ]);
        // The definition holds nothing secret; it is removed either way.
        let _ = std::fs::remove_file(&file);
        if ok? {
            Ok(())
        } else {
            Err(AutostartError::Manager("Task Scheduler refused the logon task"))
        }
    }

    fn uninstall(&self) -> Result<(), AutostartError> {
        if !self.is_installed() {
            return Ok(());
        }
        let ok = Self::schtasks(&[
            "/Delete".as_ref(),
            "/TN".as_ref(),
            self.task.as_ref(),
            "/F".as_ref(),
        ])?;
        if ok {
            Ok(())
        } else {
            Err(AutostartError::Manager("Task Scheduler could not remove the logon task"))
        }
    }

    fn is_installed(&self) -> bool {
        Self::schtasks(&["/Query".as_ref(), "/TN".as_ref(), self.task.as_ref()]).unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{LogonTaskAutostart, RunKeyAutostart};
    use crate::autostart::Autostart;

    #[test]
    fn labels_and_programs_are_checked() {
        let program = Path::new(r"C:\Program Files\Aftersight\aftersightd.exe");
        assert!(RunKeyAutostart::new("com.aftersight.daemon", program).is_ok());
        assert!(RunKeyAutostart::new("bad label", program).is_err());
        assert!(RunKeyAutostart::new("ok", Path::new("relative.exe")).is_err());
        assert!(LogonTaskAutostart::new("a\\b", program).is_err());
    }

    #[test]
    fn the_task_xml_is_per_user_and_least_privilege() {
        let task = LogonTaskAutostart::new("x", Path::new(r"C:\A & B\d.exe")).expect("task");
        let xml = task.xml("S-1-5-21-1-2-3-1001");
        assert!(xml.contains("<UserId>S-1-5-21-1-2-3-1001</UserId>"));
        assert!(xml.contains("InteractiveToken") && xml.contains("LeastPrivilege"));
        assert!(xml.contains(r"C:\A &amp; B\d.exe"));
        assert!(!xml.contains("HighestAvailable") && !xml.contains("S-1-5-18"));
    }

    #[test]
    fn a_run_value_installs_and_uninstalls_without_residue() {
        let key = format!(r"Software\Aftersight\Test\Run-{}", std::process::id());
        let program = std::env::current_exe().expect("exe");
        let item = RunKeyAutostart::under(&key, "com.aftersight.test", &program).expect("item");
        item.uninstall().expect("clean start");
        assert!(!item.is_installed());
        item.install().expect("install");
        assert_eq!(item.stored().as_deref(), Some(item.command().as_str()));
        item.install().expect("install again replaces");
        item.uninstall().expect("uninstall");
        assert!(!item.is_installed());
        item.uninstall().expect("uninstalling nothing is fine");
    }
}
