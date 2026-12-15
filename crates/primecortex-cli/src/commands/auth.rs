//! `auth` subcommand: admin password-hash generation for the web UI.

use super::*;


/// `primecortex auth hash-password [PASSWORD]` — generate a PBKDF2-HMAC-SHA256
/// hash (`$pbkdf2-sha256$i=600000$...`) for `PRIMECORTEX_ADMIN_PASSWORD_HASH`.
pub(crate) fn cmd_auth(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    match sub {
        "hash-password" | "hash" => {
            let pw = if let Some(p) = args.get(1) {
                p.clone()
            } else {
                use std::io::Read;
                eprintln!("Enter password to hash (Ctrl-D to finish):");
                let mut buf = String::new();
                std::io::stdin().read_to_string(&mut buf)?;
                buf.trim_end_matches(&['\r', '\n'][..]).to_owned()
            };
            let hash = primecortex_cli::web::auth::hash_password(&pw)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("{hash}");
            Ok(())
        }
        _ => {
            eprintln!("Usage: primecortex auth hash-password [PASSWORD]");
            Ok(())
        }
    }
}
