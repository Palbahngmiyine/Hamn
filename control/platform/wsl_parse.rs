//! Parsing of `wsl.exe` output (Requirement 5.5): pure functions compiled
//! and tested on every OS. Empty until T4.

use crate::model::{Failure, Request, Result};

/// One row of `wsl.exe --list --verbose`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Distro {
    pub name: String,
    pub state: String,
    pub version: u8,
    pub default: bool,
}

impl Distro {
    pub fn targetable(&self) -> bool {
        todo!()
    }
}

pub fn decode(_bytes: &[u8]) -> Result<String> {
    Err(Failure::new("notImplemented", "T4"))
}

pub fn parse_list_verbose(_text: &str) -> Result<Vec<Distro>> {
    Err(Failure::new("notImplemented", "T4"))
}

pub fn check_start(_request: &Request) -> Result<()> {
    Err(Failure::new("notImplemented", "T4"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = "  NAME      STATE           VERSION\r\n* Ubuntu    Running         2\r\n  Debian    Stopped         2\r\n";

    fn utf16le(text: &str) -> Vec<u8> {
        text.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    #[test]
    fn decodes_utf16le_with_bom() {
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend(utf16le(LIST));
        assert_eq!(decode(&bytes).unwrap(), LIST);
    }

    #[test]
    fn decodes_utf16le_without_bom() {
        assert_eq!(decode(&utf16le(LIST)).unwrap(), LIST);
    }

    #[test]
    fn decodes_utf8() {
        assert_eq!(decode(LIST.as_bytes()).unwrap(), LIST);
    }

    #[test]
    fn rejects_odd_length_utf16() {
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend(utf16le(LIST));
        bytes.push(b'x');
        assert_eq!(decode(&bytes).unwrap_err().code, "coreProtocol");
    }

    #[test]
    fn parses_verbose_list_with_default_marker() {
        let distros = parse_list_verbose(
            "  NAME      STATE           VERSION\n* Ubuntu    Running         2\n  Debian    Stopped         2\n",
        )
        .unwrap();
        assert_eq!(distros.len(), 2);
        let ubuntu = &distros[0];
        assert_eq!(ubuntu.name, "Ubuntu");
        assert!(ubuntu.default);
        assert_eq!(ubuntu.state, "Running");
        assert_eq!(ubuntu.version, 2);
        assert_eq!(distros[1].name, "Debian");
        assert!(!distros[1].default);
        assert_eq!(distros[1].state, "Stopped");
    }

    /// Decision (T4): no learn.microsoft.com WSL page states a naming rule,
    /// so a name with spaces cannot be ruled out; it is kept, not rejected.
    #[test]
    fn parses_names_with_spaces_is_rejected_or_kept() {
        let distros = parse_list_verbose(
            "  NAME           STATE           VERSION\n  Arch  Linux    Stopped         2\n* Ubuntu         Running         2\n",
        )
        .unwrap();
        assert_eq!(distros[0].name, "Arch  Linux");
        assert_eq!(distros[0].state, "Stopped");
        assert_eq!(distros[1].name, "Ubuntu");
        assert!(distros[1].default);
    }

    #[test]
    fn marks_wsl1_distros_as_not_targetable() {
        let distros = parse_list_verbose(
            "  NAME      STATE           VERSION\n  Legacy    Stopped         1\n",
        )
        .unwrap();
        assert_eq!(distros[0].version, 1);
        assert!(!distros[0].targetable());
    }

    #[test]
    fn empty_list_is_empty() {
        assert!(parse_list_verbose("  NAME      STATE           VERSION\n").unwrap().is_empty());
    }

    #[test]
    fn truncated_row_is_protocol_error() {
        let error = parse_list_verbose("  NAME      STATE           VERSION\n* Ubuntu\n").unwrap_err();
        assert_eq!(error.code, "coreProtocol");
    }

    #[test]
    fn start_with_resources_is_refused() {
        let request = Request {
            words: vec!["vm".into(), "start".into()],
            profile: Some("Ubuntu".into()),
            yes: true,
            cpu: Some(2),
            ..Default::default()
        };
        let error = check_start(&request).unwrap_err();
        assert_eq!(error.code, "invalidRequest");
        assert!(error.message.contains(".wslconfig"), "{}", error.message);
    }
}
