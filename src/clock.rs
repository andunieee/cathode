//! Local dates and times.

#[cfg(windows)]
use std::ffi::c_char;
use std::ffi::{CStr, CString};
use std::time::{SystemTime, UNIX_EPOCH};

pub struct Local(libc::tm);

#[cfg(not(windows))]
const SYSTEM_LOCALE: &CStr = c"";
#[cfg(windows)]
const SYSTEM_LOCALE: &CStr = c".UTF-8";

#[cfg(windows)]
unsafe extern "C" {
    fn strftime(
        buffer: *mut c_char,
        size: usize,
        format: *const c_char,
        time: *const libc::tm,
    ) -> usize;
    #[link_name = "_mktime64"]
    fn mktime(time: *mut libc::tm) -> i64;
}
#[cfg(not(windows))]
use libc::{mktime, strftime};

/// Has the names of days and months in the language of the system.
pub fn use_system_names() {
    // SAFETY: called before any other thread is running.
    unsafe { libc::setlocale(libc::LC_TIME, SYSTEM_LOCALE.as_ptr()) };
}

/// Seconds since 1970.
pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_secs() as i64)
}

pub fn local(seconds: i64) -> Local {
    let seconds = seconds as libc::time_t;
    // SAFETY: a zeroed `tm` is valid, and both pointers are to values that live here.
    let mut time: libc::tm = unsafe { std::mem::zeroed() };
    #[cfg(not(windows))]
    unsafe {
        libc::localtime_r(&seconds, &mut time)
    };
    #[cfg(windows)]
    unsafe {
        libc::localtime_s(&mut time, &seconds)
    };
    Local(time)
}

impl Local {
    /// Formats as `strftime` does, in the user's language.
    pub fn format(&self, format: &str) -> String {
        #[cfg(windows)]
        let format = format.replace("%-", "%#");
        let Ok(format) = CString::new(format) else {
            return String::new();
        };
        let mut buffer = [0u8; 128];
        // SAFETY: the length is that of the buffer.
        let written = unsafe {
            strftime(
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                format.as_ptr(),
                &self.0,
            )
        };
        String::from_utf8_lossy(&buffer[..written]).into_owned()
    }

    fn day(&self) -> (i32, i32) {
        (self.0.tm_year, self.0.tm_yday)
    }

    /// "Today", "Yesterday" or the date.
    pub fn day_name(&self) -> String {
        let today = local(now());
        if self.day() == today.day() {
            return "Today".to_string();
        }
        let mut noon = today.0;
        noon.tm_mday -= 1;
        noon.tm_hour = 12;
        // SAFETY: `mktime` takes days out of range, and `noon` is ours.
        let yesterday = unsafe { mktime(&mut noon) };
        #[allow(clippy::unnecessary_cast)]
        if self.day() == local(yesterday as i64).day() {
            return "Yesterday".to_string();
        }
        self.format("%A, %-d %B %Y")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_the_days() {
        assert_eq!(local(now()).day_name(), "Today");
        assert_eq!(local(now() - 24 * 60 * 60).day_name(), "Yesterday");
        assert!(local(0).day_name().contains("19"));
    }
}
