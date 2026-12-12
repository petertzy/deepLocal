use clap::{Parser, Subcommand};
use deeplocal_core::{
    DeepLocalConfig, ModelDescriptor, generate_api_token_secret, hash_api_token, parse_scopes,
};
use deeplocal_runtime::{LlamaCppBackend, MockBackend, RuntimeManager};
use std::{fs, net::SocketAddr, path::PathBuf, sync::Arc};

#[derive(Debug, Parser)]
#[command(
    name = "deeplocal",
    version,
    about = "deepLocal local AI runtime and desktop studio"
)]
struct Cli {
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    Hardware,
    Serve {
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        port: Option<u16>,
    },
    Models {
        #[command(subcommand)]
        command: ModelsCommand,
    },
    Token {
        #[command(subcommand)]
        command: TokenCommand,
    },
}

#[derive(Debug, Subcommand)]
enum TokenCommand {
    /// Generate a new named API token and print its secret once, plus the
    /// config snippet (hash only) needed to configure it at startup.
    Create {
        #[arg(long)]
        name: String,
        /// Scope, repeatable: inference, models, admin. Admin implies the
        /// other two. Defaults to inference.
        #[arg(long = "scope")]
        scopes: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
enum ModelsCommand {
    DescribeLocal { id: String, path: String },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();
    let cli = Cli::parse();
    let config = DeepLocalConfig::load(cli.config)?;

    match cli.command {
        Command::Hardware => {
            println!(
                "{}",
                serde_json::to_string_pretty(&deeplocal_hardware::detect_hardware())?
            );
        }
        Command::Serve { host, port } => {
            let runtime = RuntimeManager::default();
            runtime.register_backend(Arc::new(MockBackend)).await;
            runtime
                .register_backend(Arc::new(LlamaCppBackend::from_env()))
                .await;
            register_local_gguf_models(&runtime, &config.models.directory).await?;

            let host = host.unwrap_or_else(|| config.server.host.clone());
            let port = port.unwrap_or(config.server.port);
            // Refuses non-loopback binds without tokens (unless explicitly
            // opted in) and resolves auth + limit settings from config.
            let security = deeplocal_api::SecurityConfig::for_host(&config, &host)?;
            for warning in security.warnings(&host) {
                eprintln!("{warning}");
            }
            if security.auth_required {
                eprintln!(
                    "deepLocal API authentication is enabled; clients must send a named API token."
                );
            }
            let app = deeplocal_api::router_with_security_options(
                runtime,
                config.server.enable_cors,
                config.search_filters,
                config.models.directory.clone(),
                security,
            );
            let addr: SocketAddr = format!("{host}:{port}").parse()?;
            let listener = tokio::net::TcpListener::bind(addr).await?;
            println!("deepLocal API listening on http://{addr}");
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await?;
        }
        Command::Models { command } => match command {
            ModelsCommand::DescribeLocal { id, path } => {
                let descriptor = ModelDescriptor::local_gguf(id, path);
                println!("{}", serde_json::to_string_pretty(&descriptor)?);
            }
        },
        Command::Token { command } => match command {
            TokenCommand::Create { name, scopes } => {
                let scopes = if scopes.is_empty() {
                    vec!["inference".to_string()]
                } else {
                    scopes
                };
                let scopes = parse_scopes(&scopes)?;
                let secret = generate_api_token_secret();
                let hash = hash_api_token(&secret);
                println!("API token secret (shown once, store it now): {secret}");
                println!();
                println!("Add this to your config file:");
                println!();
                println!("[[auth.tokens]]");
                println!("name = \"{name}\"");
                println!(
                    "scopes = [{}]",
                    scopes
                        .iter()
                        .map(|scope| format!("\"{}\"", scope.as_str()))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                println!("secret_hash = \"{hash}\"");
                println!();
                println!(
                    "Alternatively, set an environment variable to the secret and use \
                     secret_env = \"<VAR_NAME>\" instead of secret_hash."
                );
            }
        },
    }

    Ok(())
}

async fn register_local_gguf_models(
    runtime: &RuntimeManager,
    directory: &PathBuf,
) -> anyhow::Result<()> {
    for path in collect_gguf_files(directory)? {
        let id = path
            .strip_prefix(directory)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace(std::path::MAIN_SEPARATOR, ":");
        runtime
            .register_model(ModelDescriptor::local_gguf(
                id,
                path.to_string_lossy().to_string(),
            ))
            .await;
    }
    Ok(())
}

fn collect_gguf_files(directory: &PathBuf) -> anyhow::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    if !directory.exists() {
        return Ok(files);
    }
    collect_gguf_files_inner(directory, &mut files)?;
    Ok(files)
}

fn collect_gguf_files_inner(directory: &PathBuf, files: &mut Vec<PathBuf>) -> anyhow::Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_gguf_files_inner(&path, files)?;
        } else if path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("gguf"))
        {
            files.push(path);
        }
    }
    Ok(())
}
