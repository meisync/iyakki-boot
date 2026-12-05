// SPDX-License-Identifier: MIT OR Apache-2.0
//! Kernel command line rules: validate, append, override and remove parameters.
//!
//! A line is parameters separated by single spaces. Quotes and backslashes are not allowed, so splitting on spaces is always exact.
//! This is deliberate: quoting and escaping rules differ between boot loaders, the kernel and init systems, so a line with them
//! would mean different things on different systems. Forbidding them keeps one line portable and the split exact.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt;

/// Longest command line accepted (the x86 kernel limit is 2048 including the final NUL).
pub const MAX_LEN: usize = 2047;

/// Why a command line or an edit was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CmdError {
    /// The result would be longer than the limit.
    TooLong,
    /// A character that is never allowed (control, non-ASCII, quote, backslash).
    Forbidden(char),
    /// An edit with an empty parameter name.
    EmptyKey,
    /// Editing is switched off because Secure Boot is on.
    Locked,
}

impl fmt::Display for CmdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CmdError::TooLong => write!(f, "command line longer than {MAX_LEN} bytes"),
            CmdError::Forbidden(c) => write!(f, "character {:?} is not allowed in a command line", c),
            CmdError::EmptyKey => write!(f, "empty parameter name"),
            CmdError::Locked => write!(f, "command line edits are refused while Secure Boot is on"),
        }
    }
}

/// One change to a command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Edit {
    /// Add a parameter at the end (an identical one is not added twice).
    Append(String),
    /// Replace every parameter with the same name (text before `=`), or add it.
    Override(String),
    /// Drop every parameter with this name, or exactly this `name=value` when a value is given.
    Remove(String),
}

impl Edit {
    /// Parse user text: `+x` append, `-x` remove, `x=y` override, bare `x` append.
    pub fn parse(text: &str) -> Edit {
        let t = text.trim();
        if let Some(r) = t.strip_prefix('+') {
            Edit::Append(r.to_string())
        } else if let Some(r) = t.strip_prefix('-') {
            Edit::Remove(r.to_string())
        } else if t.contains('=') {
            Edit::Override(t.to_string())
        } else {
            Edit::Append(t.to_string())
        }
    }
}

/// Policy for edits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rules {
    /// Secure Boot is on right now.
    pub secure_boot: bool,
    /// Refuse every edit while Secure Boot is on.
    pub refuse_edit_on_secure_boot: bool,
    /// Length limit.
    pub max_len: usize,
}

impl Default for Rules {
    fn default() -> Self {
        Rules { secure_boot: false, refuse_edit_on_secure_boot: true, max_len: MAX_LEN }
    }
}

/// Check one piece of text (a whole line or one parameter).
pub fn validate(s: &str) -> Result<(), CmdError> {
    for c in s.chars() {
        if !(' '..='~').contains(&c) || c == '"' || c == '\'' || c == '\\' {
            return Err(CmdError::Forbidden(c));
        }
    }
    if s.len() > MAX_LEN {
        return Err(CmdError::TooLong);
    }
    Ok(())
}

fn key_of(p: &str) -> &str {
    p.split('=').next().unwrap_or(p)
}

/// The `PARTUUID` of the volume the loader started from, in the form the kernel prints it (lower case), read from the firmware's text for
/// that volume's device path: a GPT partition's GUID (`.../HD(2,GPT,<guid>,0x1000,0x100000)`), or for an MBR partition (`HD(1,MBR,0x41465300,
/// 0x800,0x100)`) the 32-bit disk signature as 8 hex digits, a dash and the partition number as 2 hex digits (`41465300-01`, how Linux names
/// an MBR partition; KI-3941). `None` for a path without a partition node, for text that is not a GUID or a signature, and for an MBR signature
/// of 0 (an unsigned disk names nothing).
///
/// WHY (2026-12-02): the system must know WHICH DISK it was started from, to use that disk's data volume and not another's. Only the lean first
/// stage left a marker for it; a stick started in the full mode on a MacBook Pro that had an older IYAKKI on its own disk used the Mac's data (the
/// sign-in with the stick's password failed). The loader passes this GUID as `iyakki.bootpart=<guid>`; the storage code reads it. To remove:
/// delete this function, its call in the boot-uefi crate, and the reader in `iyakki-storage`.
pub fn partuuid_from_path_text(path: &str) -> Option<String> {
    let at = path.rfind("HD(")?;
    let inner = path[at + 3..].split(')').next()?;
    let mut parts = inner.split(',');
    let (number, kind, guid) = (parts.next()?, parts.next()?, parts.next()?);
    if kind == "MBR" {
        let sig = guid.strip_prefix("0x").or_else(|| guid.strip_prefix("0X")).unwrap_or(guid);
        let n: u32 = number.parse().ok().filter(|n| (1..=255).contains(n))?;
        let v = u32::from_str_radix(sig, 16).ok().filter(|v| *v != 0 && !sig.is_empty() && sig.len() <= 8)?;
        return Some(format!("{v:08x}-{n:02x}"));
    }
    if kind != "GPT" {
        return None;
    }
    let g = guid.to_ascii_lowercase();
    let shape = [8usize, 4, 4, 4, 12];
    let groups: Vec<&str> = g.split('-').collect();
    if groups.len() != 5 || groups.iter().zip(shape).any(|(s, n)| s.len() != n || !s.bytes().all(|b| b.is_ascii_hexdigit())) {
        return None;
    }
    Some(g)
}

/// The line without its serial console parameters (`console=ttyS0,115200` and the like); the count of those dropped. The loader
/// applies it on Apple firmware: Macs have no serial port, and on the 2016-2017 MacBook Pros `ttyS0` is the serial link of the
/// Bluetooth chip, so a kernel console there writes the kernel's messages into the Bluetooth controller (seen 2026-11-08 on a
/// MacBookPro14,1: every HCI command failed or timed out, "forbid DMA for kernel console" on that port). Other consoles stay.
pub fn without_serial_console(line: &str) -> (String, usize) {
    let kept: Vec<&str> = params(line).into_iter().filter(|p| !(p.starts_with("console=ttyS") || p.starts_with("earlycon=") && p.contains("ttyS"))).collect();
    let dropped = params(line).len() - kept.len();
    (kept.join(" "), dropped)
}

/// Split a line into parameters (runs of spaces collapse).
pub fn params(line: &str) -> Vec<&str> {
    line.split(' ').filter(|p| !p.is_empty()).collect()
}

/// Apply edits to a base line. The base itself must already be valid.
pub fn apply(base: &str, edits: &[Edit], rules: &Rules) -> Result<String, CmdError> {
    if !edits.is_empty() && rules.secure_boot && rules.refuse_edit_on_secure_boot {
        return Err(CmdError::Locked);
    }
    validate(base)?;
    let mut list: Vec<String> = params(base).into_iter().map(|p| p.to_string()).collect();
    for e in edits {
        match e {
            Edit::Append(t) | Edit::Override(t) | Edit::Remove(t) => {
                validate(t)?;
                if t.trim().is_empty() || key_of(t.trim()).is_empty() {
                    return Err(CmdError::EmptyKey);
                }
                if t.contains(' ') {
                    // One edit is one parameter; several need several edits.
                    return Err(CmdError::Forbidden(' '));
                }
            }
        }
        match e {
            Edit::Append(t) => {
                if !list.iter().any(|p| p == t) {
                    list.push(t.clone());
                }
            }
            Edit::Override(t) => {
                let k = key_of(t);
                let pos = list.iter().position(|p| key_of(p) == k);
                list.retain(|p| key_of(p) != k);
                let at = pos.map_or(list.len(), |p| p.min(list.len()));
                list.insert(at, t.clone());
            }
            Edit::Remove(t) => {
                if t.contains('=') {
                    list.retain(|p| p != t);
                } else {
                    list.retain(|p| key_of(p) != t.as_str());
                }
            }
        }
    }
    let out = list.join(" ");
    if out.len() > rules.max_len.min(MAX_LEN) {
        return Err(CmdError::TooLong);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_partition_the_loader_started_from_is_read_from_the_firmwares_device_path_text() {
        let usb = "PciRoot(0x0)/Pci(0x1C,0x4)/Pci(0x0,0x0)/USB(0x3,0x0)/HD(2,GPT,7C8130A9-2B0D-4E7D-B116-8210629A84AB,0x1000,0x100000)";
        assert_eq!(partuuid_from_path_text(usb).as_deref(), Some("7c8130a9-2b0d-4e7d-b116-8210629a84ab"), "lower case, as the kernel prints PARTUUID");
        // the LAST hard-drive node counts (a path can carry more than one)
        assert_eq!(partuuid_from_path_text("A/HD(1,GPT,11111111-2222-3333-4444-555555555555,0x1,0x2)/B/HD(2,GPT,AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE,0x3,0x4)").as_deref(), Some("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"));
        // an MBR partition: the kernel's PARTUUID is the 4-byte disk signature as 8 lower-case hex digits, a dash and the partition number
        // as 2 hex digits (KI-3941: the stick and the internal disk both hold IYAKKI-BOOT; the first stage must know which one started us)
        assert_eq!(partuuid_from_path_text("PciRoot(0x0)/HD(1,MBR,0x1234ABCD,0x800,0x100)").as_deref(), Some("1234abcd-01"));
        assert_eq!(partuuid_from_path_text("PciRoot(0x0)/USB(0x3,0x0)/HD(2,MBR,0x41465300,0x800,0x100)").as_deref(), Some("41465300-02"));
        assert_eq!(partuuid_from_path_text("HD(10,MBR,0xA,0x1,0x2)").as_deref(), Some("0000000a-0a"), "short signature padded, number in hex");
        assert_eq!(partuuid_from_path_text("HD(1,MBR,1234ABCD,0x1,0x2)").as_deref(), Some("1234abcd-01"), "firmware text without the 0x");
        // an MBR disk signature of 0 is no identity (the kernel prints 00000000-01 for an unsigned disk): nothing is passed
        assert_eq!(partuuid_from_path_text("HD(1,MBR,0x0,0x1,0x2)"), None);
        assert_eq!(partuuid_from_path_text("HD(1,MBR,0x123456789,0x1,0x2)"), None, "more than 32 bits");
        assert_eq!(partuuid_from_path_text("HD(1,MBR,0xZZ,0x1,0x2)"), None);
        assert_eq!(partuuid_from_path_text("HD(0,MBR,0x1234ABCD,0x1,0x2)"), None, "partition numbers start at 1");
        assert_eq!(partuuid_from_path_text("HD(256,MBR,0x1234ABCD,0x1,0x2)"), None, "an MBR has 4 primary slots; logical ones are not a boot volume");
        // a path without a partition and the firmware's `?` give nothing
        assert_eq!(partuuid_from_path_text("PciRoot(0x0)/Pci(0x1,0x0)"), None);
        assert_eq!(partuuid_from_path_text("?"), None);
        // not a GUID: refused, nothing half-parsed is put on a command line
        assert_eq!(partuuid_from_path_text("HD(2,GPT,NOT-A-GUID,0x1,0x2)"), None);
        assert_eq!(partuuid_from_path_text("HD(2,GPT,7C8130A9-2B0D-4E7D-B116-8210629A84AB-extra,0x1,0x2)"), None);
    }

    #[test]
    fn the_serial_console_is_dropped_on_request_and_nothing_else_moves() {
        let line = "console=tty0 console=ttyS0,115200 panic=20 quiet loglevel=3 iyakki.root=boot";
        assert_eq!(super::without_serial_console(line), ("console=tty0 panic=20 quiet loglevel=3 iyakki.root=boot".to_string(), 1));
        assert_eq!(super::without_serial_console("console=ttyS1 console=ttyS0,115200n8 quiet"), ("quiet".to_string(), 2));
        assert_eq!(super::without_serial_console("quiet console=tty0"), ("quiet console=tty0".to_string(), 0), "a screen console is not serial");
        assert_eq!(super::without_serial_console(""), (String::new(), 0));
    }

    use super::*;

    fn r() -> Rules {
        Rules::default()
    }

    #[test]
    fn append_override_remove() {
        let out = apply(
            "quiet root=/dev/sda1 loglevel=3",
            &[Edit::Append("nomodeset".into()), Edit::Override("loglevel=7".into()), Edit::Remove("quiet".into())],
            &r(),
        )
        .unwrap();
        assert_eq!(out, "root=/dev/sda1 loglevel=7 nomodeset");
    }

    #[test]
    fn override_keeps_position_and_collapses_duplicates() {
        let out = apply("a=1 b=2 a=3", &[Edit::Override("a=9".into())], &r()).unwrap();
        assert_eq!(out, "a=9 b=2");
    }

    #[test]
    fn append_is_idempotent_and_remove_exact_value() {
        let out = apply("x=1 x=2", &[Edit::Append("x=1".into()), Edit::Remove("x=1".into())], &r()).unwrap();
        assert_eq!(out, "x=2");
    }

    #[test]
    fn forbidden_characters() {
        assert_eq!(apply("a", &[Edit::Append("b\"c".into())], &r()), Err(CmdError::Forbidden('"')));
        assert_eq!(apply("a\nb", &[], &r()), Err(CmdError::Forbidden('\n')));
        assert!(matches!(apply("é", &[], &r()), Err(CmdError::Forbidden(_))));
        assert_eq!(apply("a", &[Edit::Append("x y".into())], &r()), Err(CmdError::Forbidden(' ')));
        assert_eq!(apply("a", &[Edit::Append("=v".into())], &r()), Err(CmdError::EmptyKey));
        assert_eq!(apply("a", &[Edit::Append("".into())], &r()), Err(CmdError::EmptyKey));
    }

    #[test]
    fn length_limit() {
        let long = "a".repeat(MAX_LEN);
        assert_eq!(apply(&long, &[], &r()).unwrap().len(), MAX_LEN);
        assert_eq!(apply(&long, &[Edit::Append("b".into())], &r()), Err(CmdError::TooLong));
        let tiny = Rules { max_len: 5, ..r() };
        assert_eq!(apply("abc", &[Edit::Append("def".into())], &tiny), Err(CmdError::TooLong));
    }

    #[test]
    fn secure_boot_refuses_edits_only() {
        let sb = Rules { secure_boot: true, ..r() };
        assert_eq!(apply("a", &[Edit::Append("b".into())], &sb), Err(CmdError::Locked));
        assert_eq!(apply("a", &[], &sb).unwrap(), "a");
        let open = Rules { secure_boot: true, refuse_edit_on_secure_boot: false, ..r() };
        assert_eq!(apply("a", &[Edit::Append("b".into())], &open).unwrap(), "a b");
        let off = Rules { secure_boot: false, ..r() };
        assert!(apply("a", &[Edit::Append("b".into())], &off).is_ok());
    }

    #[test]
    fn parse_user_text() {
        assert_eq!(Edit::parse("+x"), Edit::Append("x".into()));
        assert_eq!(Edit::parse("-x"), Edit::Remove("x".into()));
        assert_eq!(Edit::parse("x=1"), Edit::Override("x=1".into()));
        assert_eq!(Edit::parse(" x "), Edit::Append("x".into()));
    }

    #[test]
    fn spaces_collapse() {
        assert_eq!(apply("a   b", &[Edit::Remove("zz".into())], &r()).unwrap(), "a b");
    }
}
