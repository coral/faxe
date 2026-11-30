//! Hands files, folders and URLs to the desktop shell.
//!
//! Every function blocks until the request has been handed over, so call
//! them from a blocking task rather than the UI thread.
use std::{ffi::OsStr, path::Path};

/// Opens a file or URL in the application registered for it.
pub fn open(target: impl AsRef<OsStr>) -> Result<(), String> {
    platform::open(target.as_ref())
}

/// Shows a file selected in the system file manager.
pub fn reveal(path: &Path) -> Result<(), String> {
    platform::reveal(path)
}

#[cfg(not(target_os = "windows"))]
mod platform {
    use std::{ffi::OsStr, path::Path, process::Command};

    #[cfg(target_os = "macos")]
    const OPENER: &str = "open";
    #[cfg(not(target_os = "macos"))]
    const OPENER: &str = "xdg-open";

    pub fn open(target: &OsStr) -> Result<(), String> {
        run(Command::new(OPENER).arg(target))
    }

    pub fn reveal(path: &Path) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        return run(Command::new(OPENER).arg("-R").arg(path));
        // There is no portable way to select a file; show its folder instead.
        #[cfg(not(target_os = "macos"))]
        return open(path.parent().unwrap_or(path).as_os_str());
    }

    fn run(command: &mut Command) -> Result<(), String> {
        let status = command.status().map_err(|error| error.to_string())?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("{OPENER} reported {status}"))
        }
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use std::{
        ffi::OsStr,
        os::windows::process::CommandExt,
        path::Path,
        process::{Command, Stdio},
    };
    use windows::{
        Win32::{
            System::Com::{
                COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
            },
            UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
        },
        core::{HSTRING, PCWSTR, w},
    };

    pub fn open(target: &OsStr) -> Result<(), String> {
        let target = HSTRING::from(target);
        // Shell extensions that handle the "open" verb may need COM, and this
        // runs on a worker thread that nothing else has initialized.
        let com =
            unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        // The strings outlive the call, and no window owns the request.
        let instance = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                &target,
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        if com.is_ok() {
            // Balance only a successful initialization (S_OK or S_FALSE).
            unsafe { CoUninitialize() };
        }
        // ShellExecute reports success as a pseudo-handle greater than 32.
        match instance.0 as isize {
            code if code > 32 => Ok(()),
            code => Err(format!("ShellExecute failed with code {code}")),
        }
    }

    pub fn reveal(path: &Path) -> Result<(), String> {
        // Explorer exits with a non-zero status even when it succeeds, so only
        // a failure to start it is an error. Explorer parses its own command
        // line: the path must be quoted by itself, after the comma.
        let mut argument = std::ffi::OsString::from("/select,\"");
        argument.push(path);
        argument.push("\"");
        Command::new("explorer.exe")
            .raw_arg(argument)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(drop)
            .map_err(|error| error.to_string())
    }
}
