//! Parser-level tests for the I-B3 operator subcommands.

use clap::Parser;
use rxrpl_cli::{
    Cli, Commands, MetricsExport, default_metrics_url, prometheus_to_json, resolve_replay_range,
};

fn parse(args: &[&str]) -> Cli {
    let mut full = vec!["rxrpl"];
    full.extend_from_slice(args);
    Cli::try_parse_from(full).expect("CLI parse failed")
}

// -- subcommand parsing --

#[test]
fn peers_subcommand_default() {
    let cli = parse(&["peers"]);
    match cli.command {
        Commands::Peers { json } => assert!(!json),
        _ => panic!("expected Commands::Peers"),
    }
}

#[test]
fn peers_subcommand_json_flag() {
    let cli = parse(&["peers", "--json"]);
    match cli.command {
        Commands::Peers { json } => assert!(json),
        _ => panic!("expected Commands::Peers"),
    }
}

#[test]
fn server_info_accepts_json_flag() {
    let cli = parse(&["server-info", "--json"]);
    match cli.command {
        Commands::ServerInfo { json } => assert!(json),
        _ => panic!("expected Commands::ServerInfo"),
    }
}

#[test]
fn canonical_only_combines_with_resync_or_output_state() {
    for (flag, value) in [
        ("--resync-cmd", "sh helper.sh"),
        ("--output-state", "out.pack"),
    ] {
        let cli = parse(&[
            "replay-segment",
            "--state",
            "state.pack",
            "--ledgers",
            "ledger.pack",
            "--start",
            "2",
            "--end",
            "2",
            "--compact",
            "--canonical-only",
            "--no-salt-recovery",
            flag,
            value,
        ]);
        assert!(matches!(
            cli.command,
            Commands::ReplaySegment {
                canonical_only: true,
                no_salt_recovery: true,
                compact: true,
                ..
            }
        ));
    }
}

#[test]
fn validators_subcommand_default() {
    let cli = parse(&["validators"]);
    match cli.command {
        Commands::Validators { json } => assert!(!json),
        _ => panic!("expected Commands::Validators"),
    }
}

#[test]
fn validator_info_subcommand_parses() {
    let cli = parse(&["validator-info"]);
    assert!(matches!(cli.command, Commands::ValidatorInfo));
}

#[test]
fn metrics_subcommand_default_export() {
    let cli = parse(&["metrics"]);
    match cli.command {
        Commands::Metrics { endpoint, export } => {
            assert!(endpoint.is_none());
            assert_eq!(export, MetricsExport::Prometheus);
        }
        _ => panic!("expected Commands::Metrics"),
    }
}

#[test]
fn metrics_subcommand_export_json() {
    let cli = parse(&["metrics", "--export", "json"]);
    match cli.command {
        Commands::Metrics { export, .. } => assert_eq!(export, MetricsExport::Json),
        _ => panic!("expected Commands::Metrics"),
    }
}

#[test]
fn config_validate_with_path() {
    let cli = parse(&["config-validate", "/tmp/nope.toml"]);
    match cli.command {
        Commands::ConfigValidate { path } => {
            assert_eq!(path.unwrap().to_str().unwrap(), "/tmp/nope.toml");
        }
        _ => panic!("expected Commands::ConfigValidate"),
    }
}

#[test]
fn config_validate_without_path() {
    let cli = parse(&["config-validate"]);
    match cli.command {
        Commands::ConfigValidate { path } => assert!(path.is_none()),
        _ => panic!("expected Commands::ConfigValidate"),
    }
}

#[test]
fn replay_segment_accepts_explicit_checkpoint() {
    let cli = parse(&[
        "replay-segment",
        "--state",
        "/tmp/state.pack",
        "--ledgers",
        "/tmp/ledger.pack",
        "--checkpoint",
        "9",
        "--start",
        "10",
        "--end",
        "12",
        "--output-state",
        "/tmp/resume.pack",
    ]);
    match cli.command {
        Commands::ReplaySegment {
            checkpoint,
            start,
            end,
            output_state,
            ..
        } => {
            assert_eq!(checkpoint, Some(9));
            assert_eq!(start, 10);
            assert_eq!(end, 12);
            assert_eq!(output_state.unwrap().to_str(), Some("/tmp/resume.pack"));
        }
        _ => panic!("expected Commands::ReplaySegment"),
    }
}

#[test]
fn replay_range_derives_and_checks_parent_checkpoint() {
    assert_eq!(resolve_replay_range(None, 10, 12).unwrap(), 9);
    assert_eq!(resolve_replay_range(Some(9), 10, 12).unwrap(), 9);
    assert!(resolve_replay_range(Some(8), 10, 12).is_err());
    assert!(resolve_replay_range(None, 1, 1).is_err());
    assert!(resolve_replay_range(None, 12, 10).is_err());
    assert!(resolve_replay_range(None, u64::from(u32::MAX) + 1, 12).is_err());
}

// -- helpers --

#[test]
fn default_metrics_url_strips_path_and_appends_metrics() {
    assert_eq!(
        default_metrics_url("http://127.0.0.1:5005"),
        "http://127.0.0.1:5005/metrics"
    );
    assert_eq!(
        default_metrics_url("https://s1.ripple.com:51234/some/path"),
        "https://s1.ripple.com:51234/metrics"
    );
    // No scheme -> just append.
    assert_eq!(
        default_metrics_url("localhost:5005"),
        "localhost:5005/metrics"
    );
}

#[test]
fn prometheus_to_json_parses_simple_lines() {
    let body = "\
# HELP foo a counter
# TYPE foo counter
foo 42
bar{a=\"x\",b=\"y\"} 3.14
";
    let v = prometheus_to_json(body);
    let arr = v.as_array().expect("array");
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["name"], "foo");
    assert_eq!(arr[0]["value"], 42.0);
    assert_eq!(arr[1]["name"], "bar");
    assert_eq!(arr[1]["labels"]["a"], "x");
    assert_eq!(arr[1]["labels"]["b"], "y");
    #[allow(clippy::approx_constant)]
    let expected = 3.14;
    assert_eq!(arr[1]["value"], expected);
}

#[test]
fn prometheus_to_json_skips_unparseable_lines() {
    let body = "garbage line\nfoo 7\n";
    let arr = prometheus_to_json(body);
    let arr = arr.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["name"], "foo");
}
