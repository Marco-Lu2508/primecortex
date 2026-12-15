//! `trust` / `untrust` subcommands: workspace trust store
//! management (finding A1). Store: `<data-dir>/trusted-workspaces.json`
//! keyed by canonical workspace path (see `primecortex_core::trust`).

use super::*;

/// Resolve the data dir for trust commands (`--data-dir` wins, else
/// the shared `data_dir(flags)` precedence) and the target workspace
/// (first positional, else the current directory).
fn trust_target(args: &[String]) -> (PathBuf, PathBuf, bool) {
    let mut data_dir_flag: Option<PathBuf> = None;
    let mut list = false;
    let mut positional: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--list" {
            list = true;
        } else if arg == "--data-dir" {
            if let Some(next) = args.get(i + 1) {
                data_dir_flag = Some(PathBuf::from(next));
                i += 1;
            }
        } else if let Some(v) = arg.strip_prefix("--data-dir=") {
            data_dir_flag = Some(PathBuf::from(v));
        } else if !arg.starts_with('-') && positional.is_none() {
            positional = Some(PathBuf::from(arg));
        }
        i += 1;
    }
    let synthetic = Flags {
        data_dir: data_dir_flag,
        ..Default::default()
    };
    let data = data_dir(&synthetic);
    let ws = positional
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    (data, ws, list)
}

/// `primecortex trust [PATH]` — trust a workspace (its
/// `.primecortex/hooks.toml` may then load and its rules may use
/// `override_approval`). `primecortex trust --list` prints the store.
pub(crate) fn cmd_trust(args: &[String]) -> anyhow::Result<()> {
    let (data, ws, list) = trust_target(args);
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
    let (data, ws, _list) = trust_target(args);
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
        ]);
        assert!(list);
        assert_eq!(data, PathBuf::from("/tmp/pcx2-trust-data"));
        assert_eq!(ws, PathBuf::from("/tmp/some-ws"));
        let (_d, ws2, list2) = trust_target(&["/tmp/other".to_owned()]);
        assert!(!list2);
        assert_eq!(ws2, PathBuf::from("/tmp/other"));
        let (_d3, _ws3, _l3) = trust_target(&["--data-dir=/tmp/eq".to_owned()]);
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
