// SPDX-License-Identifier: MPL-2.0

//! Command-line entry point: serve the web app or manage user accounts.

use std::net::SocketAddr;
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use source_stove::config::{self, DEFAULT_BIND};
use source_stove::server::{self, AppState};
use source_stove::users::UserStore;
use source_stove::util::ensure_owned_state_dir;

#[derive(Parser)]
#[command(name = "source-stove", version, about = "Repository activity dashboard")]
struct Cli {
    /// State directory (defaults to `SOURCE_STOVE_STATE` or XDG state).
    #[arg(long, global = true, env = "SOURCE_STOVE_STATE")]
    state: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the web server and IMAP background worker.
    Serve(ServeArgs),
    /// Print the `OpenAPI` document as JSON.
    Openapi,
    /// Create and manage user accounts.
    #[command(subcommand)]
    User(UserCommand),
}

#[derive(Args)]
struct ServeArgs {
    /// Address to listen on.
    #[arg(long, default_value = DEFAULT_BIND)]
    listen: String,

    /// Directory containing the built Vite front end.
    #[arg(long)]
    web_root: Option<PathBuf>,
}

#[derive(Subcommand)]
enum UserCommand {
    /// Create a new account.
    Add {
        username: String,
        /// Read the password from standard input instead of prompting.
        #[arg(long)]
        password_stdin: bool,
    },
    /// Change an account's password.
    Passwd {
        username: String,
        /// Read the password from standard input instead of prompting.
        #[arg(long)]
        password_stdin: bool,
    },
    /// List accounts.
    List,
    /// Allow an account to sign in again.
    Enable { username: String },
    /// Block an account from signing in.
    Disable { username: String },
    /// Delete an account.
    Remove { username: String },
}

#[rocket::main]
async fn main() {
    let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).try_init();
    if let Err(error) = run().await {
        eprintln!("source-stove: {error}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), String> {
    let cli = Cli::parse();
    if matches!(cli.command, Command::Openapi) {
        println!("{}", source_stove::openapi::json_document());
        return Ok(());
    }
    let state_dir = config::resolve_state_dir(cli.state.as_ref());
    ensure_owned_state_dir(&state_dir)?;
    match cli.command {
        Command::Openapi => Ok(()),
        Command::Serve(args) => {
            let bind: SocketAddr = args
                .listen
                .parse()
                .map_err(|error| format!("invalid --listen address `{}`: {error}", args.listen))?;
            let web_root = config::resolve_web_root(args.web_root.as_ref());
            let state = AppState::new(state_dir, web_root)?;
            println!("source-stove listening on http://{bind}");
            server::serve(std::sync::Arc::new(state), bind).await
        }
        Command::User(command) => manage_users(&state_dir, command),
    }
}

fn manage_users(state_dir: &std::path::Path, command: UserCommand) -> Result<(), String> {
    let users_path = state_dir.join("users.json");
    match command {
        UserCommand::List => {
            let store = UserStore::load(&users_path)?;
            let users = store.list();
            if users.is_empty() {
                println!("no users");
            }
            for user in users {
                let status = if user.disabled { "disabled" } else { "active" };
                println!("{}\t{status}", user.username);
            }
            Ok(())
        }
        UserCommand::Add {
            username,
            password_stdin,
        } => {
            let password = read_new_password(password_stdin)?;
            let mut store = UserStore::load(&users_path)?;
            store.add(&username, &password)?;
            store.save()?;
            println!("created user {username}");
            Ok(())
        }
        UserCommand::Passwd {
            username,
            password_stdin,
        } => {
            let password = read_new_password(password_stdin)?;
            let mut store = UserStore::load(&users_path)?;
            store.set_password(&username, &password)?;
            store.save()?;
            println!("updated password for {username}; existing sessions were signed out");
            Ok(())
        }
        UserCommand::Enable { username } => {
            let mut store = UserStore::load(&users_path)?;
            store.set_disabled(&username, false)?;
            store.save()?;
            println!("enabled user {username}");
            Ok(())
        }
        UserCommand::Disable { username } => {
            let mut store = UserStore::load(&users_path)?;
            store.set_disabled(&username, true)?;
            store.save()?;
            println!("disabled user {username}");
            Ok(())
        }
        UserCommand::Remove { username } => {
            let mut store = UserStore::load(&users_path)?;
            store.remove(&username)?;
            store.save()?;
            println!("removed user {username}");
            Ok(())
        }
    }
}

fn read_new_password(from_stdin: bool) -> Result<String, String> {
    if from_stdin {
        let mut line = String::new();
        std::io::stdin()
            .read_line(&mut line)
            .map_err(|error| format!("read password from stdin: {error}"))?;
        let password = line.trim_end_matches(['\r', '\n']).to_owned();
        if password.is_empty() {
            return Err("no password was provided on standard input".to_owned());
        }
        return Ok(password);
    }
    let first = rpassword::prompt_password("Password: ").map_err(|error| format!("read password: {error}"))?;
    let second = rpassword::prompt_password("Confirm password: ")
        .map_err(|error| format!("read password confirmation: {error}"))?;
    if first != second {
        return Err("passwords do not match".to_owned());
    }
    Ok(first)
}
