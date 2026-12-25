use std::path::PathBuf;

use hypersession_core::AgentCli;
use hypersession_terminal::{
    clean_exit_marker_path, consume_clean_exit_marker, write_clean_exit_marker,
};

#[test]
fn clean_exit_marker_write_consume_and_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let markers_dir = dir.path().join("clean-exits");

    let path = write_clean_exit_marker(&markers_dir, AgentCli::Agy, 1234, Some(5678)).unwrap();
    assert!(path.exists());
    assert_eq!(
        path,
        clean_exit_marker_path(&markers_dir, AgentCli::Agy, 1234, Some(5678))
    );

    // Wrong CLI does not match or delete.
    assert!(!consume_clean_exit_marker(&markers_dir, AgentCli::Omp, 1234, Some(5678)));
    assert!(path.exists());

    // Wrong start time does not match or delete.
    assert!(!consume_clean_exit_marker(&markers_dir, AgentCli::Agy, 1234, Some(9999)));
    assert!(path.exists());

    // Matching (cli, pid, start_time) consumes and removes the marker.
    assert!(consume_clean_exit_marker(&markers_dir, AgentCli::Agy, 1234, Some(5678)));
    assert!(!path.exists());

    // Second consume returns false.
    assert!(!consume_clean_exit_marker(&markers_dir, AgentCli::Agy, 1234, Some(5678)));
}

#[test]
fn clean_exit_marker_matches_when_existing_start_time_is_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let markers_dir = dir.path().join("clean-exits");

    let path = write_clean_exit_marker(&markers_dir, AgentCli::Omp, 4321, Some(9876)).unwrap();
    assert!(path.exists());

    // Existing agent with None start_time still matches and removes the marker.
    assert!(consume_clean_exit_marker(&markers_dir, AgentCli::Omp, 4321, None));
    assert!(!path.exists());

    // Unknown marker path matches unknown start_time.
    let unknown_path = write_clean_exit_marker(&markers_dir, AgentCli::Agy, 7777, None).unwrap();
    assert!(unknown_path.exists());
    assert!(consume_clean_exit_marker(&markers_dir, AgentCli::Agy, 7777, None));
    assert!(!unknown_path.exists());

    // Unknown marker does NOT match a known start_time (PID reuse protection).
    let unknown_path2 = write_clean_exit_marker(&markers_dir, AgentCli::Agy, 8888, None).unwrap();
    assert!(!consume_clean_exit_marker(&markers_dir, AgentCli::Agy, 8888, Some(1111)));
    assert!(unknown_path2.exists());
    let _: PathBuf = unknown_path2;
}
