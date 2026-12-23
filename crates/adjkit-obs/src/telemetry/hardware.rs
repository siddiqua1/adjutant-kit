//! A rough description of the computer.

use serde::{Deserialize, Serialize};

use super::FieldRule;

const MAX_CPU_MODEL_CHARS: usize = 96;

/// Rough description of the computer, for example to compare how fast calculations run.
///
/// Contains nothing that belongs to one computer only, such as names or serial numbers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardwareSummary {
    /// Operating system, such as `linux`.
    pub os: String,
    /// Processor architecture, such as `x86_64`.
    pub arch: String,
    /// Name of the processor model. Needs the `hardware` feature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_model: Option<String>,
    /// Number of threads the processor can run at once.
    pub logical_cores: u32,
    /// Memory in GiB, rounded. Needs the `hardware` feature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_ram_gb: Option<u32>,
}

impl HardwareSummary {
    /// Describes this computer. Takes a moment, so keep the result.
    #[must_use]
    pub fn detect() -> Self {
        let cores = std::thread::available_parallelism().map_or(1, usize::from);
        let (cpu_model, total_ram_gb) = detect_cpu_and_memory();
        Self {
            os: std::env::consts::OS.to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
            cpu_model,
            logical_cores: u32::try_from(cores).unwrap_or(u32::MAX),
            total_ram_gb,
        }
    }

    /// Returns the rule that allows this summary as a field in a
    /// [`TelemetrySchema`](super::TelemetrySchema).
    #[must_use]
    pub fn field_rule() -> FieldRule {
        FieldRule::object([
            ("os", FieldRule::text(32)),
            ("arch", FieldRule::text(32)),
            ("cpu_model", FieldRule::text(MAX_CPU_MODEL_CHARS)),
            ("logical_cores", FieldRule::Integer),
            ("total_ram_gb", FieldRule::Integer),
        ])
    }
}

#[cfg(feature = "hardware")]
fn detect_cpu_and_memory() -> (Option<String>, Option<u32>) {
    use sysinfo::{CpuRefreshKind, MemoryRefreshKind, RefreshKind, System};

    let what = RefreshKind::nothing()
        .with_cpu(CpuRefreshKind::nothing())
        .with_memory(MemoryRefreshKind::nothing().with_ram());
    let Ok(system) = System::new_with_specifics(what) else {
        return (None, None);
    };
    let cpu_model = system.cpus().first().and_then(|cpu| tidy(cpu.brand()));
    (cpu_model, whole_gib(system.total_memory()))
}

#[cfg(not(feature = "hardware"))]
const fn detect_cpu_and_memory() -> (Option<String>, Option<u32>) {
    (None, None)
}

/// Collapses spaces and shortens the text. Returns `None` if nothing is left.
#[cfg(any(feature = "hardware", test))]
fn tidy(name: &str) -> Option<String> {
    let name = name
        .replace(char::is_control, " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let name: String = name.chars().take(MAX_CPU_MODEL_CHARS).collect();
    (!name.is_empty()).then_some(name)
}

#[cfg(any(feature = "hardware", test))]
fn whole_gib(bytes: u64) -> Option<u32> {
    const GIB: u64 = 1 << 30;
    let gib = bytes.saturating_add(GIB / 2) / GIB;
    // The system reports zero bytes if it does not know.
    (bytes > 0).then(|| u32::try_from(gib.max(1)).unwrap_or(u32::MAX))
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;
    use crate::telemetry::TelemetrySchema;

    #[test]
    fn the_summary_fits_its_own_rule() {
        let hardware = HardwareSummary::detect();
        assert!(hardware.logical_cores >= 1);
        assert_eq!(hardware.total_ram_gb.is_some(), cfg!(feature = "hardware"));
        let schema =
            TelemetrySchema::new().event("started", [("hardware", HardwareSummary::field_rule())]);
        let Value::Object(payload) = serde_json::json!({ "hardware": hardware }) else {
            unreachable!("this is an object");
        };
        assert_eq!(schema.check("started", &payload), Ok(()));
    }

    #[test]
    fn names_and_sizes_are_tidied() {
        assert_eq!(
            tidy("  Some   CPU\t@ 3GHz\0 ").as_deref(),
            Some("Some CPU @ 3GHz")
        );
        assert_eq!(tidy(" \n "), None);
        assert_eq!(tidy(&"x".repeat(500)).map(|name| name.len()), Some(96));
        assert_eq!(whole_gib(0), None);
        assert_eq!(whole_gib(200 << 20), Some(1));
        assert_eq!(whole_gib(33_990_000_000), Some(32));
    }
}
