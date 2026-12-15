//! `auth` subcommand: admin password-hash generation for the web UI.

use super::exit_usage;

/// `primecortex auth hash-password [PASSWORD]` — generate a PBKDF2-HMAC-SHA256
/// hash (`$pbkdf2-sha256$i=600000$...`) for `PRIMECORTEX_ADMIN_PASSWORD_HASH`.
pub(crate) fn cmd_auth(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    match sub {
        "hash-password" | "hash" => {
            let pw = if let Some(p) = args.get(1) {
                p.clone()
            } else {
                // CLI-19: single line, echo suppressed on a TTY
                // (was: whole-stdin echo read).
                eprintln!("Enter password to hash (one line):");
                let mut stdin = std::io::stdin().lock();
                primecortex_cli::read_secret_line_from(&mut stdin)?
            };
            let hash = primecortex_cli::web::auth::hash_password(&pw)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("{hash}");
            Ok(())
        }
        _ => exit_usage("Usage: primecortex auth hash-password [PASSWORD]"),
    }
}
