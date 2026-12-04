//! The supported OneiOS host phones, as `lib/devices.json` for the OneOS app's device-support check and the switch's
//! host-row warning. The source of truth is `runtime/bridges/hw/host_device.rs`; [`crate::host::TABLE`] mirrors it and
//! `table_matches_the_bridges` keeps the two in sync, so this manifest always says what this tree's xnuhost knows.
//!
//! `oneios-tool devices --json` prints the manifest; `runtime/package.sh` writes it as `lib/devices.json` in every
//! runtime package, beside `lib/switches.json`. A phone added to the host table is in the manifest with no other change.
//! The same manifest is committed at the repo root as `devices.json` (the OneOS app fetches it from
//! raw.githubusercontent.com before any runtime is staged); `the_committed_devices_json_matches_the_table` below keeps
//! that committed copy byte for byte with this tree's host table.

use std::path::PathBuf;

use clap::Parser;
use serde_json::{json, Value};

use crate::host::HostDevice;

#[derive(Parser)]
pub struct DevicesCli {
    /// print the device manifest as JSON (`lib/devices.json`), else a human table
    #[arg(long)]
    pub json: bool,
    /// a runtime folder the manifest is for; accepted for symmetry with `switches` (the table here is built-in)
    #[arg(long)]
    pub runtime: Option<PathBuf>,
}

pub fn devices_main(cli: DevicesCli) -> i32 {
    let table = crate::host::TABLE;
    if cli.json {
        let list: Vec<Value> = table.iter().map(device_json).collect();
        // Pretty-printed: the same manifest is committed at the repo root (devices.json) for the app to fetch
        // from raw.githubusercontent.com, and a human reads it there.
        println!("{}", serde_json::to_string_pretty(&json!({"devices": list})).unwrap_or_default());
    } else {
        for e in table {
            println!("{:<22} {}", e.name, e.label);
        }
    }
    0
}

/// One host device as a manifest object (the fields the app's device-support check and the switch's warning read).
fn device_json(e: &HostDevice) -> Value {
    json!({
        "name": e.name,
        "label": e.label,
        "models": e.models,
        "devices": e.devices,
        "socs": e.socs,
        "platforms": e.platforms,
        "takeover": e.takeover,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The manifest committed at the repo root as `devices.json` (the OneOS app fetches it from
    /// raw.githubusercontent.com/akshaynexus/OneiOS/main/devices.json when no runtime is staged yet) is exactly what
    /// this tree's host table prints: byte for byte, as `oneios-tool devices --json` writes it. A host-row change
    /// without a refreshed commit fails here, with the one command that refreshes it.
    #[test]
    fn the_committed_devices_json_matches_the_table() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../../devices.json");
        let committed = std::fs::read_to_string(&path).unwrap_or_else(|e| {
            panic!(
                "cannot read the repo's devices.json ({}): {e}; regenerate it with \
                 `cargo run --release --manifest-path tools/oneios-tool/Cargo.toml -- devices --json > devices.json` and commit it",
                path.display()
            )
        });
        let value =
            json!({"devices": crate::host::TABLE.iter().map(device_json).collect::<Vec<_>>()});
        // `devices --json` prints the value pretty-printed with a trailing newline; the committed file is its output.
        let want = format!("{}\n", serde_json::to_string_pretty(&value).unwrap_or_default());
        assert!(
            committed == want,
            "the repo's devices.json is stale (the host table in runtime/bridges/hw/host_device.rs moved): regenerate it with \
             `cargo run --release --manifest-path tools/oneios-tool/Cargo.toml -- devices --json > devices.json` and commit it"
        );
    }

    #[test]
    fn the_manifest_lists_every_host_row() {
        let v = json!({"devices": crate::host::TABLE.iter().map(device_json).collect::<Vec<_>>()});
        let name = |i: usize| v["devices"][i]["name"].as_str().unwrap();
        // The home device first, and both S23 and Galaxy Z Fold4 present, matching host.rs's TABLE.
        assert_eq!(name(0), "galaxy-s24-ultra");
        assert_eq!(crate::host::TABLE.len(), v["devices"].as_array().unwrap().len());
        let s23 = v["devices"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["name"] == "galaxy-s23")
            .expect("galaxy-s23 row");
        assert_eq!(s23["models"][0], "SM-S911");
        assert_eq!(s23["socs"][0], "SM8550");
        assert_eq!(s23["takeover"], false);
        let zfold4 = &v["devices"].as_array().unwrap()[crate::host::TABLE.len() - 1];
        assert_eq!(zfold4["name"], "galaxy-zfold4");
        assert_eq!(zfold4["models"][0], "SM-F936");
        assert_eq!(zfold4["socs"][0], "SM8475");
        assert_eq!(zfold4["takeover"], true);
    }
}