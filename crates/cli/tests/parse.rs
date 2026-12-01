//! Parsing tests, ported from the parsing parts of `tests/test_cli.py`,
//! `tests/test_config_cli.py` and `tests/test_account_policy_cli.py`: argv in,
//! a `Command` or a usage error out.

use std::ffi::OsStr;

use cswap::parse::{
    AccountSetting, AutoArgs, Command, ConfigAction, FallbackAction, Invocation, MenubarAction,
    ParseExit, RunArgs, SwitchStrategy, parse, translate_subcommand,
};
use cswap::prog_name;

fn argv(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
}

fn ok(args: &[&str]) -> Invocation {
    match parse(&argv(args), "cswap", false) {
        Ok(invocation) => invocation,
        Err(exit) => panic!("{args:?} failed to parse: {exit:?}"),
    }
}

fn command(args: &[&str]) -> Command {
    ok(args).command
}

fn err(args: &[&str]) -> ParseExit {
    match parse(&argv(args), "cswap", false) {
        Ok(invocation) => panic!("{args:?} parsed as {invocation:?}"),
        Err(exit) => exit,
    }
}

fn s(v: &str) -> String {
    v.to_string()
}

#[test]
fn commands_parse_to_their_variant() {
    use AccountSetting as A;
    use Command as C;
    let cases: Vec<(&[&str], Command)> = vec![
        (
            &["list"],
            C::List {
                json: false,
                token_status: false,
            },
        ),
        (
            &["ls", "--json"],
            C::List {
                json: true,
                token_status: false,
            },
        ),
        (
            &["--list", "--token-status"],
            C::List {
                json: false,
                token_status: true,
            },
        ),
        (&["status"], C::Status { json: false }),
        (&["--status", "--json"], C::Status { json: true }),
        (
            &["switch"],
            C::Switch {
                strategy: None,
                model: None,
                json: false,
            },
        ),
        (
            &["--switch"],
            C::Switch {
                strategy: None,
                model: None,
                json: false,
            },
        ),
        (
            &["switch", "--strategy", "best"],
            C::Switch {
                strategy: Some(SwitchStrategy::Best),
                model: None,
                json: false,
            },
        ),
        (
            &[
                "--switch",
                "--strategy",
                "next-available",
                "--model",
                "Opus, opus,Fable",
            ],
            C::Switch {
                strategy: Some(SwitchStrategy::NextAvailable),
                model: Some(s("Opus, opus,Fable")),
                json: false,
            },
        ),
        (
            &["switch", "--json"],
            C::Switch {
                strategy: None,
                model: None,
                json: true,
            },
        ),
        (
            &["switch", "2"],
            C::SwitchTo {
                target: s("2"),
                force: false,
                json: false,
            },
        ),
        (
            &["--switch-to", "2", "--force"],
            C::SwitchTo {
                target: s("2"),
                force: true,
                json: false,
            },
        ),
        (
            &["switch", "u@x.com", "--json"],
            C::SwitchTo {
                target: s("u@x.com"),
                force: false,
                json: true,
            },
        ),
        (
            &["add"],
            C::Add {
                slot: None,
                alias: None,
            },
        ),
        (
            &["add", "--slot", "3", "--alias", "dev"],
            C::Add {
                slot: Some(3),
                alias: Some(s("dev")),
            },
        ),
        (
            &["login"],
            C::Login {
                account: None,
                email: None,
                sso: false,
                browser: false,
                alias: None,
            },
        ),
        (
            &["login", "2", "--sso", "--browser"],
            C::Login {
                account: Some(s("2")),
                email: None,
                sso: true,
                browser: true,
                alias: None,
            },
        ),
        (
            &["login", "--email", "b@example.com", "--alias", "work"],
            C::Login {
                account: None,
                email: Some(s("b@example.com")),
                sso: false,
                browser: false,
                alias: Some(s("work")),
            },
        ),
        (
            &["--add-token"],
            C::AddToken {
                token: None,
                email: None,
                slot: None,
            },
        ),
        (
            &["--add-token", "sk-ant-oat01-abc"],
            C::AddToken {
                token: Some(s("sk-ant-oat01-abc")),
                email: None,
                slot: None,
            },
        ),
        (
            &["add-token", "sk-tok", "--slot", "3", "--email", "u@x.com"],
            C::AddToken {
                token: Some(s("sk-tok")),
                email: Some(s("u@x.com")),
                slot: Some(3),
            },
        ),
        (
            &["add-token", "-"],
            C::AddToken {
                token: Some(s("-")),
                email: None,
                slot: None,
            },
        ),
        (&["remove", "2"], C::Remove { account: s("2") }),
        (&["rm", "2"], C::Remove { account: s("2") }),
        (&["disable", "2"], C::Disable { account: s("2") }),
        (&["--disable-account", "2"], C::Disable { account: s("2") }),
        (
            &["enable", "u@x.com"],
            C::Enable {
                account: s("u@x.com"),
            },
        ),
        (&["--enable-account", "2"], C::Enable { account: s("2") }),
        (
            &["export", "/tmp/x", "--account", "2"],
            C::Export {
                path: s("/tmp/x"),
                account: Some(s("2")),
                full: false,
            },
        ),
        (
            &["--export", "/tmp/x", "--full"],
            C::Export {
                path: s("/tmp/x"),
                account: None,
                full: true,
            },
        ),
        // A filename of spaces is a path; only an empty one is rejected.
        (
            &["export", " "],
            C::Export {
                path: s(" "),
                account: None,
                full: false,
            },
        ),
        (
            &["--import", "/tmp/x", "--force"],
            C::Import {
                path: s("/tmp/x"),
                force: true,
            },
        ),
        (
            &["import", "-"],
            C::Import {
                path: s("-"),
                force: false,
            },
        ),
        (
            &["import-usage", "-", "--hold", "600"],
            C::ImportUsage {
                path: s("-"),
                hold: Some(600.0),
            },
        ),
        (
            &["import-usage", "/tmp/usage.json"],
            C::ImportUsage {
                path: s("/tmp/usage.json"),
                hold: None,
            },
        ),
        (
            &["import-usage", "-", "--hold", "0"],
            C::ImportUsage {
                path: s("-"),
                hold: Some(0.0),
            },
        ),
        (&["tui"], C::Tui),
        (&["watch"], C::Watch),
        (&["upgrade"], C::Upgrade),
        (&["update"], C::Upgrade),
        (&["--upgrade"], C::Upgrade),
        (&["purge"], C::Purge),
        (
            &["menubar"],
            C::Menubar {
                action: MenubarAction::Start,
                auto_switch: None,
            },
        ),
        (
            &["--menubar"],
            C::Menubar {
                action: MenubarAction::Start,
                auto_switch: None,
            },
        ),
        (
            &["menubar", "--install-service"],
            C::Menubar {
                action: MenubarAction::InstallService,
                auto_switch: None,
            },
        ),
        (
            &["menubar", "--uninstall-service"],
            C::Menubar {
                action: MenubarAction::UninstallService,
                auto_switch: None,
            },
        ),
        (
            &["menubar", "--service-status"],
            C::Menubar {
                action: MenubarAction::ServiceStatus,
                auto_switch: None,
            },
        ),
        (
            &["menubar", "--foreground"],
            C::Menubar {
                action: MenubarAction::Foreground,
                auto_switch: None,
            },
        ),
        (
            &["menubar", "--install-service", "--auto-switch"],
            C::Menubar {
                action: MenubarAction::InstallService,
                auto_switch: Some(true),
            },
        ),
        (
            &["menubar", "--install-service", "--no-auto-switch"],
            C::Menubar {
                action: MenubarAction::InstallService,
                auto_switch: Some(false),
            },
        ),
        // The two share a dest: the last one wins.
        (
            &["menubar", "--auto-switch", "--no-auto-switch"],
            C::Menubar {
                action: MenubarAction::Start,
                auto_switch: Some(false),
            },
        ),
        (
            &["menubar", "--no-auto-switch", "--auto-switch"],
            C::Menubar {
                action: MenubarAction::Start,
                auto_switch: Some(true),
            },
        ),
        // Policy verbs.
        (&["threshold"], C::Threshold(A::List)),
        (
            &["threshold", "2", "85"],
            C::Threshold(A::Set {
                account: s("2"),
                value: s("85"),
            }),
        ),
        (
            &["threshold", "account-2@example.test", "99.9"],
            C::Threshold(A::Set {
                account: s("account-2@example.test"),
                value: s("99.9"),
            }),
        ),
        (
            &["threshold", "dev", "-5"],
            C::Threshold(A::Set {
                account: s("dev"),
                value: s("-5"),
            }),
        ),
        // An empty PCT reaches the setter, which rejects it.
        (
            &["threshold", "2", ""],
            C::Threshold(A::Set {
                account: s("2"),
                value: s(""),
            }),
        ),
        (
            &["threshold", "2", "--unset"],
            C::Threshold(A::Unset { account: s("2") }),
        ),
        (&["priority"], C::Priority(A::List)),
        (
            &["priority", "2", "3"],
            C::Priority(A::Set {
                account: s("2"),
                value: s("3"),
            }),
        ),
        (
            &["priority", "dev", "--unset"],
            C::Priority(A::Unset { account: s("dev") }),
        ),
        (&["fallback"], C::Fallback(FallbackAction::List)),
        (
            &["fallback", "2"],
            C::Fallback(FallbackAction::Set { account: s("2") }),
        ),
        (
            &["fallback", "dev", "--unset"],
            C::Fallback(FallbackAction::Unset { account: s("dev") }),
        ),
        (&["alias"], C::Alias(A::List)),
        (
            &["alias", "2", "dev"],
            C::Alias(A::Set {
                account: s("2"),
                value: s("dev"),
            }),
        ),
        (
            &["alias", "user@example.com", "dev"],
            C::Alias(A::Set {
                account: s("user@example.com"),
                value: s("dev"),
            }),
        ),
        (
            &["alias", "2", "--unset"],
            C::Alias(A::Unset { account: s("2") }),
        ),
        (
            &["swap", "1", "2"],
            C::Swap {
                first: s("1"),
                second: s("2"),
            },
        ),
        (
            &["swap", "dev", "--debug", "user@example.com"],
            C::Swap {
                first: s("dev"),
                second: s("user@example.com"),
            },
        ),
        (
            &["move", "user@example.com", "1"],
            C::Move {
                account: s("user@example.com"),
                slot: s("1"),
            },
        ),
        (
            &["map"],
            C::Map {
                account: None,
                path: None,
            },
        ),
        (
            &["map", "2", "/tmp/x"],
            C::Map {
                account: Some(s("2")),
                path: Some(s("/tmp/x")),
            },
        ),
        (
            &["map", "user@example.com"],
            C::Map {
                account: Some(s("user@example.com")),
                path: None,
            },
        ),
        (&["unmap"], C::Unmap { path: None }),
        (
            &["unmap", "/tmp/x"],
            C::Unmap {
                path: Some(s("/tmp/x")),
            },
        ),
        (&["unclaimed"], C::Unclaimed { purge: None }),
        (
            &["unclaimed", "--purge", "x"],
            C::Unclaimed {
                purge: Some(s("x")),
            },
        ),
    ];
    for (args, expected) in cases {
        assert_eq!(command(args), expected, "{args:?}");
    }
}

#[test]
fn run_parses_its_flags_and_forwards_the_tail() {
    let run = |args: &[&str]| match command(args) {
        Command::Run(run) => run,
        other => panic!("{args:?} parsed as {other:?}"),
    };
    let base = RunArgs {
        account: Some(s("2")),
        no_share: false,
        share_history: None,
        require_session: false,
        claude_args: vec![],
    };
    let cases: Vec<(&[&str], RunArgs)> = vec![
        (&["run", "2"], base.clone()),
        (
            &["run", "user@example.com"],
            RunArgs {
                account: Some(s("user@example.com")),
                ..base.clone()
            },
        ),
        (
            &["run", "2", "--no-share"],
            RunArgs {
                no_share: true,
                ..base.clone()
            },
        ),
        (
            &["run", "2", "--share-history"],
            RunArgs {
                share_history: Some(true),
                ..base.clone()
            },
        ),
        (
            &["run", "2", "--no-share-history"],
            RunArgs {
                share_history: Some(false),
                ..base.clone()
            },
        ),
        (
            &["run", "2", "--require-session"],
            RunArgs {
                require_session: true,
                ..base.clone()
            },
        ),
        (
            &["run", "2", "--", "--resume", "--model", "x"],
            RunArgs {
                claude_args: argv(&["--resume", "--model", "x"]),
                ..base.clone()
            },
        ),
        // Args after `--` are not parsed by cswap, even when they look like ours.
        (
            &["run", "2", "--", "--no-share"],
            RunArgs {
                claude_args: argv(&["--no-share"]),
                ..base.clone()
            },
        ),
        (
            &["run"],
            RunArgs {
                account: None,
                ..base.clone()
            },
        ),
        (
            &["run", "--", "--resume"],
            RunArgs {
                account: None,
                claude_args: argv(&["--resume"]),
                ..base.clone()
            },
        ),
        (
            &["run", "--share-history"],
            RunArgs {
                account: None,
                share_history: Some(true),
                ..base.clone()
            },
        ),
        // An unambiguous prefix is the flag it abbreviates; an exact name wins.
        (
            &["run", "2", "--no-share-h"],
            RunArgs {
                share_history: Some(false),
                ..base.clone()
            },
        ),
    ];
    for (args, expected) in cases {
        assert_eq!(run(args), expected, "{args:?}");
    }
    assert!(ok(&["run", "2", "--debug"]).debug);
}

#[test]
fn auto_parses_its_overrides() {
    let auto = |args: &[&str]| match command(args) {
        Command::Auto(auto) => auto,
        other => panic!("{args:?} parsed as {other:?}"),
    };
    assert_eq!(auto(&["auto"]), AutoArgs::default());
    let full = auto(&[
        "auto",
        "--once",
        "--json",
        "--dry-run",
        "--interval",
        "30",
        "--threshold",
        "80",
        "--weekly-threshold",
        "97",
        "--cooldown",
        "120",
        "--model",
        "Fable",
        "--no-include-api-key-accounts",
        "--strategy",
        "priority-consume-first",
    ]);
    assert_eq!(
        full,
        AutoArgs {
            once: true,
            json: true,
            dry_run: true,
            interval: Some(30.0),
            threshold: Some(80.0),
            weekly_threshold: Some(97.0),
            cooldown: Some(120.0),
            model: Some(s("Fable")),
            include_api_key_accounts: Some(false),
            strategy: Some(s("priority-consume-first")),
        }
    );
    let overrides = full.overrides();
    assert_eq!(overrides.threshold, Some(80.0));
    assert_eq!(
        overrides.strategy.as_deref(),
        Some("priority-consume-first")
    );
    // Ranges are clamped by the settings merge, not rejected here.
    assert_eq!(auto(&["auto", "--interval", "1"]).interval, Some(1.0));
    assert_eq!(auto(&["auto", "--threshold", "-5"]).threshold, Some(-5.0));
    assert_eq!(
        auto(&["auto", "--include-api-key-accounts"]).include_api_key_accounts,
        Some(true)
    );
    for strategy in [
        "best",
        "weekly-first",
        "consume-first",
        "priority-consume-first",
    ] {
        assert_eq!(
            auto(&["auto", "--strategy", strategy]).strategy.as_deref(),
            Some(strategy)
        );
    }
}

#[test]
fn config_parses_actions_and_json_on_either_side() {
    let config = |args: &[&str]| match command(args) {
        Command::Config { json, action } => (json, action),
        other => panic!("{args:?} parsed as {other:?}"),
    };
    let key = || s("autoswitch.threshold");
    let cases: Vec<(&[&str], (bool, ConfigAction))> = vec![
        (&["config"], (false, ConfigAction::List)),
        (&["config", "list"], (false, ConfigAction::List)),
        (&["config", "--json"], (true, ConfigAction::List)),
        (&["config", "list", "--json"], (true, ConfigAction::List)),
        (
            &["config", "get", "autoswitch.threshold"],
            (false, ConfigAction::Get { key: key() }),
        ),
        (
            &["config", "get", "autoswitch.threshold", "--json"],
            (true, ConfigAction::Get { key: key() }),
        ),
        (
            &["config", "--json", "get", "autoswitch.threshold"],
            (true, ConfigAction::Get { key: key() }),
        ),
        (
            &["config", "set", "autoswitch.threshold", "80"],
            (
                false,
                ConfigAction::Set {
                    key: key(),
                    value: s("80"),
                },
            ),
        ),
        (
            &["config", "set", "autoswitch.threshold", "-1"],
            (
                false,
                ConfigAction::Set {
                    key: key(),
                    value: s("-1"),
                },
            ),
        ),
        (
            &["config", "unset", "autoswitch.threshold"],
            (false, ConfigAction::Unset { key: key() }),
        ),
        (&["config", "path"], (false, ConfigAction::Path)),
    ];
    for (args, expected) in cases {
        assert_eq!(config(args), expected, "{args:?}");
    }
    assert!(ok(&["config", "--debug", "path"]).debug);
}

#[test]
fn debug_is_accepted_everywhere_it_is_documented() {
    assert!(ok(&["--debug", "--status"]).debug);
    assert!(ok(&["status", "--debug"]).debug);
    assert!(!ok(&["status"]).debug);
    for verb in [
        "auto",
        "map",
        "unmap",
        "unclaimed",
        "alias",
        "threshold",
        "priority",
        "fallback",
    ] {
        assert!(ok(&[verb, "--debug"]).debug, "{verb}");
    }
}

#[test]
fn usage_errors_exit_2_with_the_python_message() {
    let cases: &[(&[&str], &str)] = &[
        (&[], "cswap: error: no command given — try 'cswap help'"),
        (
            &["--list", "--status"],
            "argument --status: not allowed with argument --list",
        ),
        (
            &["--switch-to", "2", "--list"],
            "argument --list: not allowed with argument --switch-to",
        ),
        (
            &["--export", "/tmp/x", "--import", "/tmp/x"],
            "argument --import: not allowed with argument --export",
        ),
        (
            &["--token-status", "--status"],
            "--token-status can only be used with 'list'",
        ),
        (
            &["--strategy", "best", "--list"],
            "--strategy can only be used with bare 'switch'",
        ),
        (
            &["--strategy", "next-available", "--list"],
            "--strategy can only be used with bare 'switch'",
        ),
        (
            &["switch", "2", "--strategy", "best"],
            "--strategy can only be used with bare 'switch'",
        ),
        (
            &["--switch", "--strategy", "bogus"],
            "argument --strategy: invalid choice: 'bogus' (choose from 'best', 'next-available')",
        ),
        (
            &["--switch", "--model", "Fable"],
            "--model can only be used with",
        ),
        (
            &["--list", "--slot", "3"],
            "--slot can only be used with 'add' or 'add-token'",
        ),
        (
            &["--add-account", "--slot", "x"],
            "argument --slot: invalid int value: 'x'",
        ),
        (
            &["--list", "--account", "1"],
            "--account can only be used with 'export'",
        ),
        (
            &["--list", "--force"],
            "--force can only be used with 'import' or 'switch <num|email>'",
        ),
        (
            &["--switch", "--force"],
            "--force can only be used with 'import' or 'switch <num|email>'",
        ),
        (
            &["--list", "--full"],
            "--full can only be used with 'export'",
        ),
        (
            &["--list", "--email", "u@x.com"],
            "--email can only be used with 'add-token' or 'login'",
        ),
        (&["--list", "--sso"], "--sso can only be used with 'login'"),
        (
            &["--list", "--browser"],
            "--browser can only be used with 'login'",
        ),
        (
            &["login", "--json"],
            "--json can only be used with 'list', 'status', or 'switch'",
        ),
        (
            &["--purge", "--json"],
            "--json can only be used with 'list', 'status', or 'switch'",
        ),
        (
            &["--list", "--token-status", "--json"],
            "--token-status cannot be combined with --json",
        ),
        (
            &["list", "--alias", "dev"],
            "--alias can only be used with 'add' or 'login'",
        ),
        (
            &["list", "--hold", "60"],
            "--hold can only be used with 'import-usage'",
        ),
        (
            &["import-usage", "-", "--hold", "-1"],
            "--hold must be a non-negative",
        ),
        (
            &["import-usage", "-", "--hold", "inf"],
            "--hold must be a non-negative",
        ),
        (
            &["import-usage", "-", "--hold", "nan"],
            "--hold must be a non-negative",
        ),
        (
            &["import-usage", "-", "--hold", "x"],
            "argument --hold: invalid float value: 'x'",
        ),
        (
            &["list", "--install-service"],
            "can only be used with 'menubar'",
        ),
        (&["list", "--foreground"], "can only be used with 'menubar'"),
        (
            &["menubar", "--install-service", "--uninstall-service"],
            "argument --uninstall-service: not allowed with argument --install-service",
        ),
        (
            &["menubar", "--foreground", "--service-status"],
            "argument --service-status: not allowed with argument --foreground",
        ),
        (
            &["menubar", "--install-service", "--foreground"],
            "argument --foreground: not allowed with argument --install-service",
        ),
        (
            &["menubar", "--foreground", "--auto-switch"],
            "--auto-switch/--no-auto-switch can only be used with",
        ),
        (
            &["menubar", "--service-status", "--no-auto-switch"],
            "--auto-switch/--no-auto-switch can only be used with",
        ),
        (
            &["list", "--auto-switch"],
            "--auto-switch/--no-auto-switch can only be used with",
        ),
        (
            &["disable"],
            "argument --disable-account: expected one argument",
        ),
        (
            &["remove"],
            "argument --remove-account: expected one argument",
        ),
        (&["bogus"], "unrecognized arguments: bogus"),
        (&["list", "foo", "bar"], "unrecognized arguments: foo bar"),
        (
            &["--list=x"],
            "argument --list: ignored explicit argument 'x'",
        ),
        (
            &["--s"],
            "ambiguous option: --s could match --strategy, --slot, --sso, --service-status, \
             --switch, --switch-to, --status",
        ),
        // `run` and friends are verbs on the first argument only.
        (&["--debug", "run", "2"], "unrecognized arguments: run 2"),
    ];
    for (args, message) in cases {
        let exit = err(args);
        assert_eq!(exit.code, 2, "{args:?}");
        assert!(exit.stdout.is_empty(), "{args:?}");
        assert!(
            exit.stderr
                .starts_with("usage: cswap <command> [args] [options]\n"),
            "{args:?}"
        );
        assert!(exit.stderr.contains(message), "{args:?}: {}", exit.stderr);
    }
}

#[test]
fn no_command_error_does_not_leak_the_hidden_flags() {
    let exit = err(&[]);
    assert!(!exit.stderr.contains("--add-account"));
    assert!(!exit.stderr.contains("one of the arguments"));
}

#[test]
fn an_empty_value_is_rejected_before_its_modifiers() {
    for (args, verb, metavar) in [
        (["remove", ""], "remove", "NUM|EMAIL"),
        (["disable", ""], "disable", "NUM|EMAIL"),
        (["enable", ""], "enable", "NUM|EMAIL"),
        (["switch", ""], "switch", "NUM|EMAIL"),
        (["export", ""], "export", "PATH"),
        (["import", ""], "import", "PATH"),
        (["import-usage", ""], "import-usage", "PATH"),
        (["--remove-account", ""], "remove", "NUM|EMAIL"),
        (["--disable-account", ""], "disable", "NUM|EMAIL"),
        (["--enable-account", ""], "enable", "NUM|EMAIL"),
        (["--switch-to", ""], "switch", "NUM|EMAIL"),
        (["--export", ""], "export", "PATH"),
        (["--import", ""], "import", "PATH"),
        (["--import-usage", ""], "import-usage", "PATH"),
    ] {
        let exit = err(&args);
        assert_eq!(exit.code, 2, "{args:?}");
        let message = format!("'{verb}' requires a non-empty {metavar}");
        assert!(exit.stderr.contains(&message), "{args:?}: {}", exit.stderr);
    }
    let exit = err(&["export", "", "--account", "1"]);
    assert!(exit.stderr.contains("'export' requires a non-empty PATH"));
    // `--add-token`'s empty value means "prompt me".
    assert_eq!(
        command(&["--add-token", ""]),
        Command::AddToken {
            token: None,
            email: None,
            slot: None
        }
    );
}

#[test]
fn own_parser_errors_use_their_own_usage() {
    let cases: &[(&[&str], &str, &str)] = &[
        (
            &["run", "2", "--bogus"],
            "cswap run",
            "unrecognized arguments: --bogus",
        ),
        (&["run", "2", "3"], "cswap run", "unrecognized arguments: 3"),
        (
            &["auto", "--bogus"],
            "cswap auto",
            "unrecognized arguments: --bogus",
        ),
        (
            &["auto", "--interval", "x"],
            "cswap auto",
            "argument --interval: invalid float value: 'x'",
        ),
        (
            &["auto", "--strategy", "x"],
            "cswap auto",
            "argument --strategy: invalid choice: 'x' (choose from 'best', 'weekly-first', \
             'consume-first', 'priority-consume-first')",
        ),
        (
            &["config", "bogus"],
            "cswap config",
            "argument {list,get,set,unset,path}: invalid choice: 'bogus' (choose from 'list', \
             'get', 'set', 'unset', 'path')",
        ),
        (
            &["config", "set", "k"],
            "cswap config set",
            "the following arguments are required: VALUE",
        ),
        (
            &["config", "get", "k", "--debug"],
            "cswap config",
            "unrecognized arguments: --debug",
        ),
        (
            &["config", "set", "--json", "k", "v"],
            "cswap config",
            "unrecognized arguments: --json",
        ),
        (
            &["config", "--json", "set", "k", "v"],
            "cswap config",
            "--json can only be used with list or get",
        ),
        (
            &["config", "--json", "unset", "k"],
            "cswap config",
            "--json can only be used with list or get",
        ),
        (
            &["config", "--json", "path"],
            "cswap config",
            "--json can only be used with list or get",
        ),
        (
            &["swap", "1"],
            "cswap swap",
            "the following arguments are required: NUM|EMAIL|ALIAS",
        ),
        (
            &["move"],
            "cswap move",
            "the following arguments are required: NUM|EMAIL|ALIAS, SLOT",
        ),
        (
            &["move", "1", "--debug"],
            "cswap move",
            "the following arguments are required: SLOT",
        ),
        (
            &["map", "a", "b", "c"],
            "cswap map",
            "unrecognized arguments: c",
        ),
        (
            &["unmap", "a", "b"],
            "cswap unmap",
            "unrecognized arguments: b",
        ),
        (
            &["unclaimed", "--purge"],
            "cswap unclaimed",
            "argument --purge: expected one argument",
        ),
        (
            &["alias", "2"],
            "cswap alias",
            "NAME is required (or pass --unset to remove the alias)",
        ),
        (&["alias", "2", ""], "cswap alias", "NAME is required"),
        (
            &["alias", "--unset"],
            "cswap alias",
            "NUM|EMAIL is required with --unset",
        ),
        (
            &["alias", "2", "dev", "--unset"],
            "cswap alias",
            "--unset does not take a NAME argument",
        ),
        (
            &["threshold", "2"],
            "cswap threshold",
            "PCT is required (or pass --unset to remove the override)",
        ),
        (
            &["threshold", "--unset"],
            "cswap threshold",
            "NUM|EMAIL is required with --unset",
        ),
        (
            &["threshold", "2", "85", "--unset"],
            "cswap threshold",
            "--unset does not take a PCT argument",
        ),
        (
            &["threshold", "2", "--unset", "85"],
            "cswap threshold",
            "--unset does not take a PCT argument",
        ),
        (
            &["priority", "2"],
            "cswap priority",
            "TIER is required (or pass --unset)",
        ),
        (
            &["priority", "--unset"],
            "cswap priority",
            "NUM|EMAIL|ALIAS is required with --unset",
        ),
        (
            &["priority", "2", "3", "--unset"],
            "cswap priority",
            "--unset does not take a TIER argument",
        ),
        (
            &["priority", "2", "", "--unset"],
            "cswap priority",
            "--unset does not take a TIER argument",
        ),
        (
            &["fallback", "--unset"],
            "cswap fallback",
            "NUM|EMAIL|ALIAS is required with --unset",
        ),
        (
            &["fallback", "2", "3"],
            "cswap fallback",
            "unrecognized arguments: 3",
        ),
    ];
    for (args, prog, message) in cases {
        let exit = err(args);
        assert_eq!(exit.code, 2, "{args:?}");
        assert!(
            exit.stderr.starts_with(&format!("usage: {prog} ")),
            "{args:?}: {}",
            exit.stderr
        );
        assert!(
            exit.stderr.contains(&format!("\n{prog}: error: {message}")),
            "{args:?}: {}",
            exit.stderr
        );
    }
    // An empty PCT is not "a PCT argument" next to --unset (the Python's truthiness).
    assert_eq!(
        command(&["threshold", "2", "", "--unset"]),
        Command::Threshold(AccountSetting::Unset { account: s("2") })
    );
}

#[test]
fn bare_cswap_opens_the_dashboard_only_at_a_terminal() {
    let invocation = parse(&[], "cswap", true).unwrap();
    assert_eq!(invocation.command, Command::Tui);
    assert_eq!(err(&[]).code, 2);
}

#[test]
fn translate_rewrites_only_a_leading_verb() {
    let t = |args: &[&str]| translate_subcommand(&argv(args));
    assert_eq!(t(&["--list"]), argv(&["--list"]));
    assert_eq!(t(&["--switch", "--json"]), argv(&["--switch", "--json"]));
    assert_eq!(t(&[]), Vec::<String>::new());
    assert_eq!(t(&["switch"]), argv(&["--switch"]));
    assert_eq!(
        t(&["switch", "--strategy", "best"]),
        argv(&["--switch", "--strategy", "best"])
    );
    assert_eq!(t(&["switch", "2"]), argv(&["--switch-to", "2"]));
    assert_eq!(
        t(&["switch", "u@x.com", "--json"]),
        argv(&["--switch-to", "u@x.com", "--json"])
    );
    assert_eq!(t(&["list"]), argv(&["--list"]));
    assert_eq!(t(&["ls"]), argv(&["--list"]));
    assert_eq!(t(&["status"]), argv(&["--status"]));
    assert_eq!(t(&["add"]), argv(&["--add-account"]));
    assert_eq!(t(&["rm", "2"]), argv(&["--remove-account", "2"]));
    assert_eq!(t(&["upgrade"]), argv(&["--upgrade"]));
    assert_eq!(t(&["update"]), argv(&["--upgrade"]));
    assert_eq!(t(&["menubar"]), argv(&["--menubar"]));
    assert_eq!(
        t(&["export", "b.cswap", "--full"]),
        argv(&["--export", "b.cswap", "--full"])
    );
    assert_eq!(
        t(&["add-token", "sk-tok", "--slot", "3"]),
        argv(&["--add-token", "sk-tok", "--slot", "3"])
    );
    assert_eq!(t(&["bogus"]), argv(&["bogus"]));
}

#[test]
fn help_and_version_exit_0_on_stdout() {
    for args in [&["--help"][..], &["help"], &["-h"], &["--he"]] {
        let exit = err(args);
        assert_eq!(exit.code, 0, "{args:?}");
        assert!(exit.stderr.is_empty());
        let out = &exit.stdout;
        assert!(out.contains("Multi-Account Switcher"));
        assert!(out.contains("switch <num|email>"));
        assert!(out.contains("export <path>"));
        assert!(out.contains("import <path>"));
        assert!(out.contains("upgrade "));
        assert!(out.contains("cswap run <num|email> [-- ...]"));
        assert!(out.contains("cswap alias"));
        assert!(out.contains("cswap auto"));
        assert!(out.contains("cswap config"));
        assert!(out.contains("cswap fallback [num|email]"));
        assert!(out.contains("--slot"));
        // The legacy spellings are hidden from the options; only the closing
        // note mentions them.
        let options = out.split("Flags combine with subcommands:").next().unwrap();
        for hidden in ["--add-account", "--switch ", "--list", "--status"] {
            assert!(!options.contains(hidden), "{hidden}");
        }
        assert!(out.contains("keep working"));
    }
    let version = err(&["--version"]);
    assert_eq!(version.code, 0);
    assert_eq!(
        version.stdout,
        format!("cswap {}\n", env!("CARGO_PKG_VERSION"))
    );

    let run = err(&["run", "--help"]);
    assert_eq!(run.code, 0);
    assert!(run.stdout.contains("--no-share"));
    assert!(run.stdout.contains("this terminal only"));
    assert!(run.stdout.contains("--share-history, --no-share-history"));
    assert!(run.stdout.contains("This is the default"));

    let auto = err(&["auto", "--help"]);
    assert_eq!(auto.code, 0);
    assert!(auto.stdout.contains("--weekly-threshold"));
    assert!(auto.stdout.contains("--once"));

    let fallback = err(&["fallback", "--help"]);
    assert_eq!(fallback.code, 0);
    assert!(
        fallback
            .stdout
            .starts_with("usage: cswap fallback [-h] [--unset] [--report] [--reset] [--json]")
    );
    let current = err(&["current", "--help"]);
    assert_eq!(current.code, 0);
    assert!(
        current
            .stdout
            .starts_with("usage: cswap current [-h] [--json] [--field FIELD] [--debug]\n")
    );
}

#[test]
fn fallback_report_and_current_parse() {
    use cswap::parse::{CurrentField, FallbackAction};
    let cmd = |args: &[&str]| parse(&argv(args), "cswap", false).unwrap().command;
    assert_eq!(
        cmd(&["fallback", "--report"]),
        Command::Fallback(FallbackAction::Report {
            json: false,
            reset: false
        })
    );
    assert_eq!(
        cmd(&["fallback", "--report", "--reset", "--json"]),
        Command::Fallback(FallbackAction::Report {
            json: true,
            reset: true
        })
    );
    assert!(cmd(&["fallback", "--report", "--json"]).json());
    assert_eq!(
        cmd(&["current"]),
        Command::Current {
            json: false,
            field: None
        }
    );
    assert_eq!(
        cmd(&["current", "--field", "org-uuid"]),
        Command::Current {
            json: false,
            field: Some(CurrentField::OrgUuid)
        }
    );
    assert!(cmd(&["current", "--json"]).json());
    let bad = err(&["current", "--field", "x"]);
    assert_eq!(bad.code, 2);
    assert!(bad.stderr.contains(
        "argument --field: invalid choice: 'x' (choose from 'number', 'email', 'alias', \
         'org', 'org-uuid')"
    ));
}

#[test]
fn config_help_names_every_setting() {
    let help = err(&["config", "--help"]).stdout;
    assert!(help.contains("unset"));
    for spec in cswap_core::settings::SETTING_SPECS {
        assert!(
            help.contains(&spec.dotted()),
            "{} missing from config help",
            spec.dotted()
        );
    }
    assert!(
        err(&["config", "get", "--help"])
            .stdout
            .starts_with("usage: cswap config get [-h] [--json] KEY\n")
    );
}

#[test]
fn help_follows_the_program_name() {
    let help = parse(&argv(&["--help"]), "claude-swap", false)
        .unwrap_err()
        .stdout;
    assert!(help.starts_with("usage: claude-swap <command> [args] [options]\n"));
    assert!(help.contains("  claude-swap fallback [num|email]"));
    assert!(!help.contains("QQQQQ"));
    let run = parse(&argv(&["run", "--bogus"]), "claude-swap", false).unwrap_err();
    assert!(
        run.stderr
            .starts_with("usage: claude-swap run [-h] [--no-share]\n")
    );
    assert!(
        run.stderr
            .contains("\nclaude-swap run: error: unrecognized arguments: --bogus\n")
    );
    // Any other name fills the template.
    let other = parse(&argv(&["swap", "--help"]), "cs", false)
        .unwrap_err()
        .stdout;
    assert!(other.starts_with("usage: cs swap [-h]"));
}

#[test]
fn prog_name_strips_paths_and_launcher_extensions() {
    let p = |a: &str| prog_name(Some(OsStr::new(a)));
    assert_eq!(p("/usr/local/bin/cswap"), "cswap");
    assert_eq!(p("claude-swap"), "claude-swap");
    assert_eq!(p("cswap.exe"), "cswap");
    assert_eq!(p("CSWAP.EXE"), "CSWAP");
    assert_eq!(p("cswap.py"), "cswap");
    assert_eq!(p("__main__.py"), "cswap");
    assert_eq!(p("python3"), "cswap");
    assert_eq!(p(""), "cswap");
    assert_eq!(prog_name(None), "cswap");
}

#[test]
fn service_actions_parse() {
    use cswap::parse::{Command, ServiceAction};
    let cmd = |args: &[&str]| parse(&argv(args), "cswap", false).map(|i| i.command);
    assert_eq!(
        cmd(&["service"]),
        Ok(Command::Service {
            action: ServiceAction::Status,
            json: false
        })
    );
    assert_eq!(
        cmd(&["service", "install", "--json"]),
        Ok(Command::Service {
            action: ServiceAction::Install,
            json: true
        })
    );
    let bad = cmd(&["service", "launch"]).unwrap_err();
    assert_eq!(bad.code, 2);
    assert!(bad.stderr.contains(
        "cswap service: error: argument ACTION: invalid choice: 'launch' (choose from 'install', \
         'uninstall', 'start', 'stop', 'restart', 'status')"
    ));
    let help = cmd(&["service", "--help"]).unwrap_err();
    assert!(
        help.stdout
            .starts_with("usage: cswap service [-h] [--json] [--debug]")
    );
}
