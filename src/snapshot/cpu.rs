//! The CPU features a dumped server may rely on. CRIU copies the server's
//! memory as it is, JIT-compiled code included, and on aarch64 it checks
//! nothing about the CPU it restores on: code the JVM compiled for an
//! instruction the new CPU lacks dies with SIGILL, and SVE code compiled for
//! one vector length computes wrong results under another.
//!
//! `checkpoint` records the features of the CPU it dumps on next to the
//! images; `resume` refuses a CPU that lacks any of them or has another SVE
//! vector length, so the job starts cold instead.

use std::fmt;
use std::path::Path;

use anyhow::{bail, Context, Result};

const FILE: &str = "cpu";

/// `PR_SVE_GET_VL` from `<linux/prctl.h>`, which the libc crate does not
/// export on every target.
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const PR_SVE_GET_VL: libc::c_int = 51;
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const PR_SVE_VL_LEN_MASK: libc::c_int = 0xffff;

/// The auxiliary vector's hardware capabilities and the SVE vector length in
/// bytes, when the CPU has SVE.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Features {
    hwcap: u64,
    hwcap2: u64,
    sve_vector_length: Option<u32>,
}

impl Features {
    #[cfg(target_os = "linux")]
    pub fn current() -> Self {
        let (hwcap, hwcap2) = unsafe {
            (
                libc::getauxval(libc::AT_HWCAP),
                libc::getauxval(libc::AT_HWCAP2),
            )
        };
        Self {
            hwcap,
            hwcap2,
            sve_vector_length: sve_vector_length(),
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub fn current() -> Self {
        Self {
            hwcap: 0,
            hwcap2: 0,
            sve_vector_length: None,
        }
    }

    /// Why code compiled on `self` may not run on `target`, if it may not.
    pub fn missing_on(&self, target: &Features) -> Option<String> {
        let mut reasons = Vec::new();
        let hwcap = self.hwcap & !target.hwcap;
        if hwcap != 0 {
            reasons.push(format!("HWCAP bits {hwcap:#x}"));
        }
        let hwcap2 = self.hwcap2 & !target.hwcap2;
        if hwcap2 != 0 {
            reasons.push(format!("HWCAP2 bits {hwcap2:#x}"));
        }
        if let Some(saved) = self.sve_vector_length {
            if target.sve_vector_length != Some(saved) {
                reasons.push(format!(
                    "an SVE vector length of {saved} bytes (here {})",
                    target
                        .sve_vector_length
                        .map_or_else(|| "no SVE".to_string(), |vl| format!("{vl} bytes"))
                ));
            }
        }
        (!reasons.is_empty()).then(|| reasons.join(", "))
    }

    fn parse(text: &str) -> Result<Self> {
        let mut features = Self {
            hwcap: 0,
            hwcap2: 0,
            sve_vector_length: None,
        };
        for field in text.split_whitespace() {
            let (key, value) = field
                .split_once('=')
                .with_context(|| format!("unreadable field {field:?}"))?;
            let hex = || u64::from_str_radix(value.trim_start_matches("0x"), 16);
            match key {
                "hwcap" => features.hwcap = hex()?,
                "hwcap2" => features.hwcap2 = hex()?,
                "sve_vl" if value != "none" => features.sve_vector_length = Some(value.parse()?),
                "sve_vl" => {}
                _ => bail!("unknown field {key:?}"),
            }
        }
        Ok(features)
    }
}

impl fmt::Display for Features {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "hwcap={:#x} hwcap2={:#x} sve_vl=",
            self.hwcap, self.hwcap2
        )?;
        match self.sve_vector_length {
            Some(vl) => write!(f, "{vl}"),
            None => write!(f, "none"),
        }
    }
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
fn sve_vector_length() -> Option<u32> {
    let vl = unsafe { libc::prctl(PR_SVE_GET_VL, 0, 0, 0, 0) };
    (vl >= 0).then_some((vl & PR_SVE_VL_LEN_MASK) as u32)
}

#[cfg(all(target_os = "linux", not(target_arch = "aarch64")))]
fn sve_vector_length() -> Option<u32> {
    None
}

/// Records this CPU's features in the dump directory `dump`.
pub fn record(dump: &Path) -> Result<()> {
    std::fs::write(dump.join(FILE), Features::current().to_string())
        .with_context(|| format!("recording the CPU features in {}", dump.display()))
}

/// Fails when the server dumped into `dump` may rely on a feature this CPU
/// lacks. A dump from before the features were recorded passes.
pub fn check(dump: &Path) -> Result<()> {
    let path = dump.join(FILE);
    if !path.exists() {
        return Ok(());
    }
    let text = std::fs::read_to_string(&path)?;
    let saved = Features::parse(&text).with_context(|| format!("reading {}", path.display()))?;
    if let Some(missing) = saved.missing_on(&Features::current()) {
        bail!("the server was dumped on a CPU with {missing} that this one lacks");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn features(hwcap: u64, hwcap2: u64, sve_vector_length: Option<u32>) -> Features {
        Features {
            hwcap,
            hwcap2,
            sve_vector_length,
        }
    }

    #[test]
    fn a_superset_of_the_features_runs_the_dump() {
        let graviton2 = features(0b0111, 0, None);
        let graviton3 = features(0b1111, 0b1, Some(32));
        assert_eq!(graviton2.missing_on(&graviton3), None);
        assert_eq!(graviton2.missing_on(&graviton2), None);
    }

    #[test]
    fn missing_features_and_another_vector_length_are_refused() {
        let graviton2 = features(0b0111, 0, None);
        let graviton3 = features(0b1111, 0b1, Some(32));
        let graviton4 = features(0b1111, 0b11, Some(16));
        assert_eq!(
            graviton3.missing_on(&graviton2).unwrap(),
            "HWCAP bits 0x8, HWCAP2 bits 0x1, an SVE vector length of 32 bytes (here no SVE)"
        );
        assert_eq!(
            graviton3.missing_on(&graviton4).unwrap(),
            "an SVE vector length of 32 bytes (here 16 bytes)"
        );
        assert_eq!(
            graviton4.missing_on(&graviton3).unwrap(),
            "HWCAP2 bits 0x2, an SVE vector length of 16 bytes (here 32 bytes)"
        );
    }

    #[test]
    fn the_recorded_features_read_back() {
        for saved in [features(0x1234, 0x5, Some(16)), features(0x1, 0, None)] {
            assert_eq!(Features::parse(&saved.to_string()).unwrap(), saved);
        }
        assert!(Features::parse("hwcap=0x1 vendor=x").is_err());
    }

    #[test]
    fn a_dump_without_recorded_features_passes() {
        let dump = tempfile::TempDir::new().unwrap();
        check(dump.path()).unwrap();
        record(dump.path()).unwrap();
        check(dump.path()).unwrap();
    }
}
