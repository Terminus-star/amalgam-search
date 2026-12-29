// SPDX-FileCopyrightText: 2026 Seifelden Abdelmonem
// SPDX-License-Identifier: MIT OR Apache-2.0

//! packaging/systemd/install-changes-helper.sh, without root: its functions
//! run against a temporary allowlist.
use std::process::Command;

const SCRIPT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/packaging/systemd/install-changes-helper.sh"
);

fn run(dir: &std::path::Path, body: &str) {
    let status = Command::new("bash")
        .arg("-c")
        .arg(format!("set -euo pipefail; source {SCRIPT:?}; {body}"))
        .env("AMS_CHANGES_CONF", dir.join("changes.conf"))
        .env("DIR", dir)
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn a_second_run_and_a_second_user_only_add_lines() {
    let dir = tempfile::tempdir().unwrap();
    let conf = dir.path().join("changes.conf");
    std::fs::write(&conf, "# header\nuid 1000\nbtrfs /home/one\n").unwrap();
    run(
        dir.path(),
        r#"for i in 1 2; do add_line "$CONF" "uid 1000"; add_line "$CONF" "uid 1001"; add_line "$CONF" "btrfs /home/two"; done"#,
    );
    assert_eq!(
        std::fs::read_to_string(&conf).unwrap(),
        "# header\nuid 1000\nbtrfs /home/one\nuid 1001\nbtrfs /home/two\n"
    );
}

#[test]
fn the_dropin_allows_exactly_the_listed_ntfs_devices() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("changes.conf"),
        "uid 1000\nntfs /mnt/a /dev/sda1\n# ntfs /mnt/b /dev/sdb1\nntfs /mnt/c /dev/mapper/c\n",
    )
    .unwrap();
    run(dir.path(), r#"DROPIN="$DIR/d/devices.conf"; write_dropin"#);
    let dropin = std::fs::read_to_string(dir.path().join("d/devices.conf")).unwrap();
    let rules: Vec<&str> = dropin.lines().skip(1).collect();
    assert_eq!(
        rules,
        ["[Service]", "DeviceAllow=/dev/sda1 r", "DeviceAllow=/dev/mapper/c r"]
    );
}
