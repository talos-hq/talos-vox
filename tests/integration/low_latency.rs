//! Latency-under-load safeguards: bounded Tokio workers, Parakeet threads &
//! startup warmup, cached ModifierGuard rescan policy, and paste pre-delay.

#[cfg(target_os = "linux")]
use std::time::{Duration, UNIX_EPOCH};
use voxtype::config::Config;
use voxtype::output::paste::effective_pre_paste_delay_ms;

#[test]
fn daemon_worker_threads_caps_large_core_counts() {
    assert_eq!(voxtype::daemon_worker_threads(1), 2);
    assert_eq!(voxtype::daemon_worker_threads(2), 2);
    assert_eq!(voxtype::daemon_worker_threads(4), 4);
    assert_eq!(voxtype::daemon_worker_threads(8), 8);
    assert_eq!(voxtype::daemon_worker_threads(16), 8);
    assert_eq!(voxtype::daemon_worker_threads(128), 8);
}

#[test]
fn parakeet_threads_config_parses_and_is_in_schema() {
    let default_cfg = voxtype::config::ParakeetConfig::default();
    assert_eq!(default_cfg.threads, None);

    let cfg: Config = toml::from_str(
        r#"
engine = "parakeet"
[parakeet]
model = "parakeet-tdt-0.6b-v2"
threads = 4
"#,
    )
    .unwrap();
    assert_eq!(cfg.parakeet.as_ref().unwrap().threads, Some(4));

    let found = voxtype::config::schema::find_key("parakeet.threads")
        .expect("parakeet.threads must be registered in config schema");
    assert_eq!(found.spec().table, "parakeet");
    assert_eq!(found.spec().section, "Engine");
    assert_eq!(found.spec().field, "threads");
    assert_eq!(
        voxtype::config::schema::resolve("parakeet.threads", &cfg),
        Some(serde_json::json!(4))
    );
}

#[test]
fn parakeet_warmup_helper_tolerates_failure_and_uses_half_second_silence() {
    assert_eq!(voxtype::transcribe::PARAKEET_WARMUP_SAMPLES, 8_000);

    let mut called_len = 0usize;
    let ok = voxtype::transcribe::run_warmup("test-parakeet", |samples| {
        called_len = samples.len();
        assert!(samples.iter().all(|&s| s == 0.0));
        Ok::<(), &str>(())
    });
    assert!(ok);
    assert_eq!(called_len, 8_000);

    let failed = voxtype::transcribe::run_warmup("test-parakeet", |_| {
        Err::<(), &str>("simulated warmup failure")
    });
    assert!(!failed);
}

#[test]
fn effective_pre_paste_delay_honors_explicit_low_delay_and_keeps_default() {
    assert_eq!(effective_pre_paste_delay_ms(0), 100);
    assert_eq!(effective_pre_paste_delay_ms(25), 25);
    assert_eq!(effective_pre_paste_delay_ms(30), 30);
}

#[cfg(target_os = "linux")]
#[test]
fn modifier_guard_cache_rescan_policy_avoids_redundant_dev_input_scans() {
    use voxtype::output::modifier_guard::{should_rescan_devices, ModifierGuard};

    let t1 = Some(UNIX_EPOCH + Duration::from_secs(100));
    let t2 = Some(UNIX_EPOCH + Duration::from_secs(101));

    // Unpopulated cache always scans.
    assert!(should_rescan_devices(false, None, t1, false));
    // Populated cache with unchanged /dev/input mtime and no read error reuses fds.
    assert!(!should_rescan_devices(true, t1, t1, false));
    // Hotplug changes /dev/input mtime -> rescan.
    assert!(should_rescan_devices(true, t1, t2, false));
    // Any EVIOCGKEY error (disconnected device) -> rescan.
    assert!(should_rescan_devices(true, t1, t1, true));
    // Missing mtime metadata falls back safely to rescan.
    assert!(should_rescan_devices(true, t1, None, false));

    // Smoke test cached() twice without panicking.
    let _g1 = ModifierGuard::cached();
    let _g2 = ModifierGuard::cached();
}
