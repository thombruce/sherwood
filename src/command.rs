//! Commands: a site's binary run with one (`mysite migrate`, `mysite
//! add-user ada`) does that and stops, rather than serving (`Site::command`,
//! dispatched by `Site::serve`).

use std::fmt::{Display, Write as _};
use std::future::Future;
use std::io::IsTerminal;
use std::pin::Pin;
use std::sync::Arc;

/// What a command gets: the site's state, the words after its name, and a
/// way to read a secret.
#[non_exhaustive]
pub struct CommandContext<S> {
    /// The site's own state (`Site::with_state`): a pool, say.
    pub state: S,
    /// The words after the command's name (`["ada"]` for `add-user ada`),
    /// as given: each command parses its own.
    pub args: Vec<String>,
    input: Input,
}

// Where a secret comes from: standard input, or (in tests) given text.
#[derive(Clone)]
pub enum Input {
    Stdin,
    #[cfg(any(test, feature = "testing"))]
    Given(String),
}

impl<S: Sync> CommandContext<S> {
    /// A secret (a password): read without echo from a terminal, after
    /// `prompt`; else a line of standard input, its newline dropped (piped:
    /// `printf '%s' "$pw" | mysite add-user ada`, out of the shell's
    /// history).
    ///
    /// # Errors
    /// Standard input can't be read.
    pub async fn secret(&self, prompt: &str) -> Result<String, String> {
        // Nothing at all on a pipe is "no secret"; an empty one (Enter at a
        // terminal, a bare newline piped) is an empty secret, for the
        // command's own rules to refuse.
        const NONE: &str = "no secret on standard input (pipe one in, or run in a terminal)";
        let line = match &self.input {
            #[cfg(any(test, feature = "testing"))]
            Input::Given(text) if text.is_empty() => return Err(NONE.to_owned()),
            #[cfg(any(test, feature = "testing"))]
            Input::Given(text) => text.clone(),
            Input::Stdin => {
                let prompt = prompt.to_owned();
                let read = tokio::task::spawn_blocking(move || {
                    if std::io::stdin().is_terminal() {
                        // Ended without Enter (Ctrl-D): end the prompt's line.
                        rpassword::prompt_password(prompt)
                            .inspect_err(|_| eprintln!())
                            .map(Some)
                    } else {
                        let mut line = String::new();
                        let read = std::io::stdin().read_line(&mut line)?;
                        Ok((read > 0).then_some(line))
                    }
                })
                .await
                .map_err(|err| err.to_string())?
                .map_err(|err| format!("reading the secret: {err}"))?;
                let Some(line) = read else {
                    return Err(NONE.to_owned());
                };
                line
            }
        };
        Ok(line.trim_end_matches(['\n', '\r']).to_owned())
    }
}

pub type CommandFn<S> = Arc<
    dyn Fn(CommandContext<S>) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>>
        + Send
        + Sync,
>;

// What runs before a command that needs the site's database: its
// migrations (`Site::migrations`), or nothing.
pub type BeforeFn =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> + Send + Sync>;

// Why a command didn't run: it failed (as it said, or unknown, or a
// clash), or the migrations before it did.
#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    Command(String),
    Migration(String),
}

// Whether `args`' command needs the migrations run first: a registered
// command that isn't `migrate` itself (which is the migrating). Not `help`,
// not an unknown name or a typo (refused without touching the database),
// not a site whose commands clash.
pub fn migrates_first<S>(commands: &[Command<S>], args: &[String]) -> bool {
    let Some(name) = args.first() else {
        return false;
    };
    clash(commands).is_none()
        && name != "migrate"
        && commands.iter().any(|command| command.name == name)
}

// Run `args`' command as `serve` does: `before` first when the command
// needs it (`migrates_first`), then the command. None for no command.
pub async fn run<S: Clone + Sync>(
    commands: &[Command<S>],
    state: &S,
    before: Option<&BeforeFn>,
    program: &str,
    args: &[String],
    input: Input,
) -> Option<Result<String, Failure>> {
    if let Some(before) = before
        && migrates_first(commands, args)
        && let Err(why) = before().await
    {
        return Some(Err(Failure::Migration(why)));
    }
    dispatch(commands, state, program, args, input)
        .await
        .map(|done| done.map_err(Failure::Command))
}

// A registered command: its name, what follows it (`NAME`), one line on
// what it does, and the function.
#[derive(Clone)]
pub struct Command<S> {
    pub name: &'static str,
    pub usage: &'static str,
    pub summary: &'static str,
    pub run: CommandFn<S>,
}

// Box a site's command function.
pub fn boxed<S, F, Fut, E>(command: F) -> CommandFn<S>
where
    F: Fn(CommandContext<S>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<String, E>> + Send + 'static,
    E: Display,
{
    Arc::new(move |ctx| {
        let running = command(ctx);
        Box::pin(async move { running.await.map_err(|err| err.to_string()) })
    })
}

// Why the commands can't run: one named `help` (Sherwood's), or a name
// registered twice (`.accounts()` registers add-user and set-password).
pub fn clash<S>(commands: &[Command<S>]) -> Option<String> {
    commands.iter().enumerate().find_map(|(i, command)| {
        if command.name == "help" {
            return Some("a command can't be named help: that's Sherwood's".to_owned());
        }
        commands.iter().take(i).any(|c| c.name == command.name).then(|| {
            format!(
                "command {} is registered twice (`.accounts()` registers add-user and set-password; `.migrations()`, migrate)",
                command.name
            )
        })
    })
}

// Run what `args` names: None for none (so serve), else what it said or
// why it failed. `help` lists the commands; an unknown one is refused with
// that list.
pub async fn dispatch<S: Clone + Sync>(
    commands: &[Command<S>],
    state: &S,
    program: &str,
    args: &[String],
    input: Input,
) -> Option<Result<String, String>> {
    let (name, rest) = args.split_first()?;
    if let Some(why) = clash(commands) {
        return Some(Err(why));
    }
    if matches!(name.as_str(), "help" | "--help" | "-h") {
        return Some(Ok(help(commands, program)));
    }
    let Some(command) = commands.iter().find(|c| c.name == name) else {
        return Some(Err(format!(
            "unknown command {name}\n\n{}",
            help(commands, program)
        )));
    };
    let ctx = CommandContext {
        state: state.clone(),
        args: rest.to_vec(),
        input,
    };
    Some((command.run)(ctx).await)
}

// "usage: mysite [COMMAND]" and each command with its usage and summary.
fn help<S>(commands: &[Command<S>], program: &str) -> String {
    let lines: Vec<(String, &str)> = commands
        .iter()
        .map(|c| {
            (
                format!("{} {}", c.name, c.usage).trim_end().to_owned(),
                c.summary,
            )
        })
        .chain(std::iter::once(("help".to_owned(), "list these commands")))
        .collect();
    let width = lines.iter().map(|(said, _)| said.len()).max().unwrap_or(0);
    let mut out = format!("usage: {program} [COMMAND]  (none: serve)\n\ncommands:");
    for (said, summary) in lines {
        let _ = write!(out, "\n  {said:width$}  {summary}");
    }
    out
}

// Tests are allowed to panic (asserts); the panic-restriction lints target the
// long-running server, not the test harness.
#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use std::sync::Arc;

    use super::{Command, Input, boxed, dispatch};

    fn commands() -> Vec<Command<u32>> {
        vec![
            Command {
                name: "greet",
                usage: "NAME",
                summary: "say hello",
                run: boxed(|ctx: super::CommandContext<u32>| async move {
                    let secret = ctx.secret("Secret: ").await?;
                    Ok::<_, String>(format!(
                        "hello {} ({}, {secret})",
                        ctx.args.join(" "),
                        ctx.state
                    ))
                }),
            },
            Command {
                name: "fail",
                usage: "",
                summary: "always fails",
                run: boxed(|_| async { Err::<String, _>("it failed") }),
            },
        ]
    }

    // No words serves; a command gets its words, the state and its secret
    // (a newline dropped), its failure as it said it; `help` lists them
    // with their usage; an unknown one is refused with that list.
    #[tokio::test]
    async fn commands_run_by_name() -> Result<(), String> {
        let commands = commands();
        let run = |args: &[&str], input: &str| {
            let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
            let commands = commands.clone();
            let input = Input::Given(input.to_owned());
            async move { dispatch(&commands, &7, "mysite", &args, input).await }
        };
        assert_eq!(run(&[], "").await, None, "none: serve");
        assert_eq!(
            run(&["greet", "ada", "b"], "pw\n").await,
            Some(Ok("hello ada b (7, pw)".to_owned()))
        );
        assert_eq!(
            run(&["greet", "ada"], "pw\r\n").await,
            Some(Ok("hello ada (7, pw)".to_owned())),
            "a CRLF line"
        );
        assert_eq!(
            run(&["greet", "ada"], "pw  \n").await,
            Some(Ok("hello ada (7, pw  )".to_owned())),
            "a secret's own spaces kept"
        );
        assert_eq!(
            run(&["greet", "ada"], "\n").await,
            Some(Ok("hello ada (7, )".to_owned())),
            "an empty secret is one, for the command's rules"
        );
        assert_eq!(
            run(&["greet", "ada"], "").await,
            Some(Err(
                "no secret on standard input (pipe one in, or run in a terminal)".to_owned()
            ))
        );
        assert_eq!(run(&["fail"], "").await, Some(Err("it failed".to_owned())));
        let help = run(&["help"], "").await.ok_or("help")??;
        for flag in ["--help", "-h"] {
            assert_eq!(run(&[flag], "").await, Some(Ok(help.clone())), "{flag}");
        }
        assert!(help.starts_with("usage: mysite [COMMAND]"), "{help}");
        assert!(help.contains("  greet NAME  say hello"), "{help}");
        assert!(help.contains("  help        list these commands"), "{help}");
        let unknown = run(&["frobnicate"], "").await.ok_or("unknown")?;
        assert!(
            matches!(&unknown, Err(why) if why.starts_with("unknown command frobnicate") && why.contains("greet NAME")),
            "{unknown:?}"
        );
        Ok(())
    }

    // `serve` dispatches before `load`, so dispatch refuses a clash itself,
    // saying which.
    #[tokio::test]
    async fn dispatch_refuses_clashing_commands() {
        let mut twice = commands();
        twice.extend(commands());
        let args = vec!["fail".to_owned()];
        let said = dispatch(&twice, &0, "mysite", &args, Input::Given(String::new())).await;
        assert!(
            matches!(&said, Some(Err(why)) if why.starts_with("command greet is registered twice")),
            "{said:?}"
        );
        let mut help = commands();
        help.push(Command {
            name: "help",
            usage: "",
            summary: "",
            run: boxed(|_| async { Ok::<_, String>(String::new()) }),
        });
        let said = dispatch(&help, &0, "mysite", &args, Input::Given(String::new())).await;
        assert!(
            matches!(&said, Some(Err(why)) if why.contains("can't be named help")),
            "{said:?}"
        );
    }

    // The migrations (`before`) run for a registered command but
    // `migrate`: not for none, `help`, a typo, `migrate`, or clashing
    // commands; their failure stops the command, saying why.
    #[tokio::test]
    async fn migrations_run_before_a_registered_command_only() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let runs = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&runs);
        let before: super::BeforeFn = Arc::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        });
        let mut registered = commands();
        registered.push(Command {
            name: "migrate",
            usage: "",
            summary: "",
            run: boxed(|_| async { Ok::<_, String>("Migrated.".to_owned()) }),
        });
        let mut twice = registered.clone();
        twice.extend(commands());
        for (commands, args, migrated) in [
            (&registered, &[][..], 0),
            (&registered, &["help"][..], 0),
            (&registered, &["--version"][..], 0),
            (&registered, &["mirgate"][..], 0),
            (&registered, &["migrate"][..], 0),
            (&twice, &["fail"][..], 0),
            (&registered, &["fail"][..], 1),
        ] {
            runs.store(0, Ordering::SeqCst);
            let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
            let input = Input::Given("pw".to_owned());
            super::run(commands, &0, Some(&before), "mysite", &args, input).await;
            assert_eq!(runs.load(Ordering::SeqCst), migrated, "{args:?}");
        }
        let failing: super::BeforeFn =
            Arc::new(|| Box::pin(async { Err("no database".to_owned()) }));
        let args = vec!["fail".to_owned()];
        let said = super::run(
            &registered,
            &0,
            Some(&failing),
            "mysite",
            &args,
            Input::Given(String::new()),
        )
        .await;
        assert_eq!(
            said,
            Some(Err(super::Failure::Migration("no database".to_owned())))
        );
    }
}
