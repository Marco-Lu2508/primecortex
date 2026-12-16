//! `trust` / `untrust` subcommands: workspace trust store
//! management (finding A1). Store: `<data-dir>/trusted-workspaces.json`
//! keyed by canonical workspace path (see `primecortex_core::trust`).

use super::*;

/// Resolve the data dir for trust commands (`--data-dir` wins, else
/// the shared `data_dir(flags)` precedence) and the target workspace
/// (first positional, else the current directory).
///
/// CLI-22: resolution goes through the strict shared parser
/// (`--list` peeled as a local bool), so unknown flags, a trailing
/// value-less `--data-dir`, and extra positionals are usage errors —
/// never a silent fall-back to the default data dir or cwd.
fn trust_target(args: &[String]) -> Result<(PathBuf, PathBuf, bool), String> {
    if args.iter().any(|a| a.starts_with("--list=")) {
        return Err("--list takes no value".to_owned());
    }
    let list = args.iter().any(|a| a == "--list");
    let parser_args = peel_local_flags(args, &[], &["list"]);
    let flags = parse_flags_inner(&parser_args).map_err(|e| e.to_string())?;
    if flags.common.positional.len() > 1 {
        return Err(
            "usage: primecortex trust [PATH] [--list] [--data-dir DIR] | untrust [PATH] [--data-dir DIR]"
                .to_owned(),
        );
    }
    let data = data_dir(&flags);
    let ws = flags
        .common
        .positional
        .first()
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    Ok((data, ws, list))
}

/// `primecortex trust [PATH]` — trust a workspace (its
/// `.primecortex/hooks.toml` may then load and its rules may use
/// `override_approval`). `primecortex trust --list` prints the store.
pub(crate) fn cmd_trust(args: &[String]) -> anyhow::Result<()> {
    let (data, ws, list) = match trust_target(args) {
        Ok(target) => target,
        Err(message) => exit_usage(&message),
    };
    if list {
        let keys =
            primecortex_core::list_trusted_workspaces(&data).map_err(|e| anyhow::anyhow!("{e}"))?;
        if keys.is_empty() {
            println!("(no trusted workspaces)");
        } else {
            for key in keys {
                println!("{key}");
            }
        }
        return Ok(());
    }
    let key = primecortex_core::trust_workspace(&data, &ws).map_err(|e| anyhow::anyhow!("{e}"))?;
    println!("trusted {key}");
    Ok(())
}

/// `primecortex untrust [PATH]` — remove a workspace from the trust
/// store (its hooks stop loading; its rules tighten-only again).
pub(crate) fn cmd_untrust(args: &[String]) -> anyhow::Result<()> {
    let (data, ws, _list) = match trust_target(args) {
        Ok(target) => target,
        Err(message) => exit_usage(&message),
    };
    let removed =
        primecortex_core::untrust_workspace(&data, &ws).map_err(|e| anyhow::anyhow!("{e}"))?;
    let key = primecortex_core::canonical_workspace_key(&ws);
    if removed {
        println!("untrusted {key}");
    } else {
        println!("not trusted: {key} (no store entry removed)");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trust_target_parses_flags_and_positional() {
        let (data, ws, list) = trust_target(&[
            "--data-dir".to_owned(),
            "/tmp/pcx2-trust-data".to_owned(),
            "--list".to_owned(),
            "/tmp/some-ws".to_owned(),
        ])
        .expect("valid trust args");
        assert!(list);
        assert_eq!(data, PathBuf::from("/tmp/pcx2-trust-data"));
        assert_eq!(ws, PathBuf::from("/tmp/some-ws"));
        let (_d, ws2, list2) = trust_target(&["/tmp/other".to_owned()]).expect("positional");
        assert!(!list2);
        assert_eq!(ws2, PathBuf::from("/tmp/other"));
        let (_d3, _ws3, _l3) = trust_target(&["--data-dir=/tmp/eq".to_owned()]).expect("eq form");
    }

    #[test]
    fn trust_untrust_roundtrip_via_commands() {
        let base = std::env::temp_dir().join(format!(
            "pcx2-trust-cmd-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        let data = base.join("data");
        let ws = base.join("ws");
        std::fs::create_dir_all(&ws).expect("ws");
        let args = vec![
            "--data-dir".to_owned(),
            data.display().to_string(),
            ws.display().to_string(),
        ];
        cmd_trust(&args).expect("trust");
        let keys = primecortex_core::list_trusted_workspaces(&data).expect("list");
        assert_eq!(keys.len(), 1);
        let list_args = vec![
            "--data-dir".to_owned(),
            data.display().to_string(),
            "--list".to_owned(),
        ];
        cmd_trust(&list_args).expect("list");
        cmd_untrust(&args).expect("untrust");
        assert!(
            primecortex_core::list_trusted_workspaces(&data)
                .expect("list")
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod trust_strict_tests {
    use super::trust_target;

    /// CLI-22: unknown flags / extra positionals / value-less
    /// `--data-dir` are errors, never silent wrong-store trust.
    #[test]
    fn trust_target_rejects_sloppy_args() {
        let err = trust_target(&["--bogus".to_owned(), "/tmp/ws".to_owned()])
            .expect_err("unknown flag must err");
        assert!(err.contains("--bogus"), "{err}");
        let err = trust_target(&["/tmp/a".to_owned(), "/tmp/b".to_owned()])
            .expect_err("extra positional must err");
        assert!(err.contains("usage:"), "{err}");
        let err = trust_target(&["--data-dir".to_owned()]).expect_err("missing value");
        assert!(err.contains("--data-dir"), "{err}");
        let err = trust_target(&["--list=x".to_owned()]).expect_err("bool with value");
        assert!(err.contains("--list"), "{err}");
    }
}
