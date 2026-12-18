//! Where a new shell starts when nothing says otherwise: the user's home
//! folder, here or on another machine.
//!
//! The core starts a terminal without a folder in its own working directory,
//! which for a core started by Windows is `C:\WINDOWS\system32`. So hc-tui
//! always names the folder, and asks another machine for its home once.

/// This machine's home folder.
pub fn local() -> Option<String> {
    std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .ok()
        .filter(|h| !h.is_empty())
}

/// Commands that print the home folder, to try in order on a machine whose
/// system we don't know. `cmd` is first: Windows often has an `sh` too (Git),
/// and its `$HOME` is not a path Windows programs take.
pub fn probes() -> [Vec<String>; 2] {
    [
        // UTF-8, so a name outside ASCII survives.
        vec!["cmd", "/d", "/c", "chcp 65001>nul&echo %USERPROFILE%"],
        vec!["sh", "-c", r#"printf %s "$HOME""#],
    ]
    .map(|argv| argv.into_iter().map(String::from).collect())
}

/// The folder in a probe's output; `None` when it printed no usable path
/// (nothing, or a variable that was not set and came back as typed).
pub fn parse(stdout: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(stdout);
    let path = text.trim_start_matches('\u{feff}').trim();
    let absolute = path.starts_with('/') || crate::copy::is_windows_path(path);
    (absolute && !path.contains('%') && !path.contains('\n')).then(|| path.to_string())
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn takes_a_windows_home_with_its_line_end() {
        assert_eq!(parse(b"C:\\Users\\bomba\r\n").as_deref(), Some("C:\\Users\\bomba"));
    }

    #[test]
    fn takes_a_unix_home() {
        assert_eq!(parse(b"/home/piotr").as_deref(), Some("/home/piotr"));
    }

    #[test]
    fn refuses_what_is_not_a_path() {
        assert_eq!(parse(b""), None);
        assert_eq!(parse(b"%USERPROFILE%\r\n"), None);
        assert_eq!(parse(b"not found"), None);
    }
}
