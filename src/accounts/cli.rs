//! The account commands: `add-user NAME` and `set-password NAME`.
//!
//! `Site::accounts` registers them (`Site::command`), so `mysite add-user
//! ada` prompts for the password without echo, or reads it from standard
//! input when piped, so it stays out of the shell's history:
//!
//! ```text
//! read -rs pw && printf '%s' "$pw" | mysite add-user ada
//! ```
//!
//! `run` is the commands' work, for a site that wires its own.

use super::rules::{check_name, check_password};
use super::{Inserted, Store, backend};

/// The commands `run` takes.
pub const COMMANDS: [&str; 2] = ["add-user", "set-password"];

/// What to print for a command it doesn't know.
pub const USAGE: &str = "usage: [add-user NAME | set-password NAME] (the password on stdin)";

/// Runs `command` for `name` with `password`: what to say when it's done.
///
/// # Errors
/// Why it isn't: a name or password refused, a name taken or unknown, the
/// store failing, or an unknown command.
pub async fn run<St: Store>(
    store: &St,
    command: &str,
    name: &str,
    password: &str,
) -> Result<String, String> {
    if !COMMANDS.contains(&command) {
        return Err(USAGE.to_owned());
    }
    if command == "add-user" {
        check_name(name)?;
    }
    check_password(password)?;
    let hash = backend::hash(password)
        .await
        .map_err(|err| err.to_string())?;
    if command == "add-user" {
        match store
            .insert(name, &hash)
            .await
            .map_err(|err| err.to_string())?
        {
            Inserted::Made(_) => Ok(format!("Added {name}.")),
            Inserted::Taken => Err(format!("{name} is taken.")),
        }
    } else {
        let changed = store
            .set_password_hash(name, &hash)
            .await
            .map_err(|err| err.to_string())?;
        if changed {
            Ok(format!("Changed {name}'s password (their sessions end)."))
        } else {
            Err(format!("There's no {name}."))
        }
    }
}

// A registered account command: `NAME`, then the password (`secret`), then
// `run` over the site's store.
pub(crate) async fn command<St: Store, S: Sync>(
    store: St,
    command: &'static str,
    ctx: crate::CommandContext<S>,
) -> Result<String, String> {
    // One NAME, not a flag (`add-user --help` would otherwise be a name:
    // `check_name` allows `-`).
    let [name] = ctx.args.as_slice() else {
        return Err(format!(
            "usage: {command} NAME (the password prompted for, or on stdin)"
        ));
    };
    if name.starts_with('-') {
        return Err(format!(
            "usage: {command} NAME (the password prompted for, or on stdin)"
        ));
    }
    // A name `add-user` would refuse, refused before the password's asked.
    if command == "add-user" {
        check_name(name)?;
    }
    let password = ctx.secret("Password: ").await?;
    run(&store, command, name, &password).await
}
