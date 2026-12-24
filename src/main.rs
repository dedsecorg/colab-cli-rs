mod auth;
pub mod browse;
mod chat;
mod cli;
mod client;
mod commands;
mod context;
mod helpers;
mod pad;
mod runtime;
mod ssh;
mod state;
mod update;

#[cfg(test)]
mod flag_tests;

#[allow(unused_imports)]
use self::cli::*;
#[allow(unused_imports)]
use self::context::*;
#[allow(unused_imports)]
use self::helpers::*;

use anyhow::{Context, Result};
use clap::{CommandFactory, Parser};
use std::io;

const BUNDLED_README: &str = include_str!("../README.md");
const BUNDLED_SKILL: &str = include_str!("../SKILL.md");

fn main() -> Result<()> {
    let handle = std::thread::Builder::new()
        .name("colab-main".to_string())
        .stack_size(8 * 1024 * 1024)
        .spawn(real_main)
        .context("failed to spawn colab main thread")?;
    match handle.join() {
        Ok(res) => res,
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

fn real_main() -> Result<()> {
    let mut cli = Cli::parse();
    if cli.public_api && cli.no_public_api {
        eprintln!("error: --public-api cannot be used with --no-public-api");
        std::process::exit(2);
    }
    let Some(command) = cli.command.take() else {
        let help = Cli::command().render_help().to_string();
        print!("{help}");
        if !help.ends_with('\n') {
            println!();
        }
        return Ok(());
    };
    let use_public_api = (cli.public_api || cli.no_public_api).then_some(cli.public_api);
    let use_public_api =
        resolve_use_public_api(use_public_api, || std::env::var("COLAB_CLI_PUBLIC_API"))?;

    match &command {
        Commands::Version => {
            println!("Version: {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Commands::Readme => {
            print!("{BUNDLED_README}");
            return Ok(());
        }
        Commands::Skill => {
            print!("{BUNDLED_SKILL}");
            return Ok(());
        }
        Commands::Completions { shell } => {
            let mut cmd = Cli::command();
            clap_complete::generate(*shell, &mut cmd, "colab", &mut io::stdout());
            return Ok(());
        }
        Commands::Pay => {
            let url = "https://colab.research.google.com/signup";
            println!("[colab] Opening {url}...");
            let _ = open::that(url);
            return Ok(());
        }
        _ => {}
    }

    if cli.logtostderr {
        tracing_subscriber::fmt()
            .with_env_filter("debug")
            .with_writer(io::stderr)
            .init();
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(Box::pin(run_async(cli, command, use_public_api)))
}

fn should_run_background_update_hook(cmd: &Commands) -> bool {
    match cmd {
        Commands::Version
        | Commands::Pay
        | Commands::Readme
        | Commands::Skill
        | Commands::Completions { .. }
        | Commands::Update { .. } => false,
        Commands::Specs { json: true }
        | Commands::Usage { json: true }
        | Commands::Attach { json: true, .. }
        | Commands::Whoami { json: true }
        | Commands::TestPublicApi { json: true } => false,
        Commands::Secret { json, action } => {
            if *json {
                return false;
            }
            !matches!(
                action,
                SecretAction::List { json: true, .. } | SecretAction::Get { .. }
            )
        }
        Commands::Auth { json, action, .. } => {
            if *json {
                return false;
            }
            !matches!(
                action,
                Some(
                    AuthAction::Status { json: true }
                        | AuthAction::List { json: true }
                        | AuthAction::Token
                        | AuthAction::Secret {
                            action: SecretAction::List { json: true, .. }
                                | SecretAction::Get { .. }
                        }
                )
            )
        }
        Commands::Ssh {
            proxy_mode, cmd, ..
        } => !*proxy_mode && cmd.is_empty(),
        Commands::Dev { json, action, .. } => {
            if *json {
                return false;
            }
            !matches!(
                action,
                Some(
                    DevAction::Status { json: true, .. }
                        | DevAction::Exec { json: true, .. }
                        | DevAction::Win { json: true, .. }
                )
            )
        }
        _ => true,
    }
}

async fn run_async(cli: Cli, command: Commands, use_public_api: Option<bool>) -> Result<()> {
    let ctx = AppContext::new(&cli, use_public_api)?;

    if should_run_background_update_hook(&command) {
        update::maybe_run_background_update(&ctx.settings_store).await;
    }

    match command {
        Commands::Version
        | Commands::Pay
        | Commands::Readme
        | Commands::Skill
        | Commands::Completions { .. } => {
            unreachable!("handled in main")
        }

        cmd @ (Commands::Update { .. }
        | Commands::Logout { .. }
        | Commands::Whoami { .. }
        | Commands::Secret { .. }
        | Commands::TestPublicApi { .. }
        | Commands::InitGcpProjectForPublicApi { .. }
        | Commands::Specs { .. }
        | Commands::Usage { .. }) => commands::admin::run(&ctx, cmd).await?,

        cmd @ (Commands::New { .. }
        | Commands::Attach { .. }
        | Commands::Sessions { .. }
        | Commands::Status { .. }
        | Commands::Stop { .. }
        | Commands::RestartKernel { .. }
        | Commands::Url { .. }) => commands::sessions::run(&ctx, cmd).await?,

        cmd @ (Commands::Pad { .. } | Commands::Dev { .. }) => {
            commands::pad_dev::run(&ctx, cmd).await?
        }

        cmd @ (Commands::Ls { .. }
        | Commands::Rm { .. }
        | Commands::Upload { .. }
        | Commands::Download { .. }
        | Commands::Edit { .. }
        | Commands::Drivemount { .. }
        | Commands::Auth { .. }
        | Commands::Log { .. }) => commands::fs_auth::run(&ctx, cmd).await?,

        cmd @ (Commands::Exec { .. }
        | Commands::Repl { .. }
        | Commands::Run { .. }
        | Commands::Install { .. }) => commands::exec_run::run(&ctx, cmd).await?,

        cmd @ (Commands::Ssh { .. } | Commands::Chat { .. }) => {
            commands::ssh_chat::run(&ctx, cmd).await?
        }
    }

    Ok(())
}
