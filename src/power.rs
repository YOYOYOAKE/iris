use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Power::{
    PowerClearRequest, PowerCreateRequest, PowerRequestDisplayRequired, PowerSetRequest,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, UOI_NAME,
};
use windows::Win32::System::Shutdown::LockWorkStation;
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::Threading::{
    POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

/// Explicit named PowerRequest (`powercfg /requests` shows our exact reason string).
/// Automatically clears DISPLAY request on Drop so it can never leak overnight.
pub struct DisplayGuard {
    handle: HANDLE,
    active: bool,
}

impl DisplayGuard {
    pub fn new(reason: &str) -> windows::core::Result<Self> {
        let mut wide: Vec<u16> = reason.encode_utf16().chain(std::iter::once(0)).collect();
        let ctx = REASON_CONTEXT {
            Version: 0, // POWER_REQUEST_CONTEXT_VERSION
            Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
            Reason: REASON_CONTEXT_0 {
                SimpleReasonString: PWSTR(wide.as_mut_ptr()),
            },
        };
        let handle = unsafe { PowerCreateRequest(&ctx)? };
        Ok(Self {
            handle,
            active: false,
        })
    }

    pub fn set_awake(&mut self, keep_awake: bool) {
        if keep_awake == self.active {
            return;
        }
        unsafe {
            if keep_awake {
                if PowerSetRequest(self.handle, PowerRequestDisplayRequired).is_ok() {
                    self.active = true;
                }
            } else {
                let _ = PowerClearRequest(self.handle, PowerRequestDisplayRequired);
                self.active = false;
            }
        }
    }

    pub fn is_active(&self) -> bool {
        self.active
    }
}

impl Drop for DisplayGuard {
    fn drop(&mut self) {
        unsafe {
            if self.active {
                let _ = PowerClearRequest(self.handle, PowerRequestDisplayRequired);
                self.active = false;
            }
            if !self.handle.is_invalid() {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

pub fn get_idle_seconds() -> f64 {
    unsafe {
        let mut lii = LASTINPUTINFO {
            cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };
        if !GetLastInputInfo(&mut lii).as_bool() {
            return 0.0;
        }
        let tick = (GetTickCount64() & 0xFFFF_FFFF) as u32;
        let elapsed_ms = tick.wrapping_sub(lii.dwTime);
        elapsed_ms as f64 / 1000.0
    }
}

/// Accurate lock-screen detection via input desktop name ("Default" when unlocked;
/// NULL / "Winlogon" when locked or UAC secure desktop is active).
pub fn is_workstation_locked() -> bool {
    unsafe {
        // DESKTOP_READOBJECTS = 0x0001
        let hdesk = match OpenInputDesktop(Default::default(), false, windows::Win32::System::StationsAndDesktops::DESKTOP_ACCESS_FLAGS(0x0001)) {
            Ok(h) => h,
            Err(_) => return true,
        };
        let mut buf = [0u16; 64];
        let mut needed: u32 = 0;
        let ok = GetUserObjectInformationW(
            windows::Win32::Foundation::HANDLE(hdesk.0),
            UOI_NAME,
            Some(buf.as_mut_ptr() as *mut _),
            (buf.len() * std::mem::size_of::<u16>()) as u32,
            Some(&mut needed),
        );
        let _ = CloseDesktop(hdesk);
        if ok.is_err() {
            return true;
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let name = String::from_utf16_lossy(&buf[..end]);
        !name.eq_ignore_ascii_case("Default")
    }
}

pub fn lock_workstation() {
    let _ = unsafe { LockWorkStation() };
    let _ = PCWSTR::null();
}
