#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use deeplocal_core::{DeepLocalConfig, ModelDescriptor};
use deeplocal_runtime::{LlamaCppBackend, MockBackend, RuntimeManager};
use std::{fs, path::PathBuf, sync::Arc};
use tauri::{Manager, RunEvent, State, WindowEvent};

const API_HOST: &str = "127.0.0.1";
const API_PORT: u16 = 14567;
const MAX_DOCUMENT_BYTES: u64 = 8 * 1024 * 1024;

struct ApiAddress(String);
struct RuntimeState(RuntimeManager);

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            let models_directory = desktop_models_directory(app)?;
            fs::create_dir_all(&models_directory)?;

            let resource_dir = app
                .path()
                .resource_dir()
                .map_err(|error| anyhow::anyhow!(error))?;
            configure_llama_server(&resource_dir);

            let listener = tauri::async_runtime::block_on(bind_api_listener(API_HOST, API_PORT))?;
            app.manage(ApiAddress(format!("http://{API_HOST}:{API_PORT}")));
            let runtime = RuntimeManager::default();
            app.manage(RuntimeState(runtime.clone()));
            tauri::async_runtime::spawn(start_api(models_directory, listener, API_PORT, runtime));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![api_base_url, read_local_document])
        .on_window_event(|window, event| {
            if matches!(event, WindowEvent::CloseRequested { .. }) {
                // Closing the desktop window must terminate the Tauri process so
                // RunEvent::Exit can shut down any llama-server children.
                window.app_handle().exit(0);
            }
        })
        .build(tauri::generate_context!())?;

    app.run(|app, event| {
        if matches!(event, RunEvent::Exit) {
            let runtime = app.state::<RuntimeState>().0.clone();
            tauri::async_runtime::block_on(runtime.shutdown());
        }
    });
    Ok(())
}

async fn bind_api_listener(host: &str, port: u16) -> anyhow::Result<tokio::net::TcpListener> {
    tokio::net::TcpListener::bind((host, port))
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "Could not start the deepLocal API on {host}:{port}: {error}. Close the application using this port and restart deepLocal."
            )
        })
}

#[tauri::command]
fn api_base_url(address: State<'_, ApiAddress>) -> String {
    address.0.clone()
}

#[tauri::command]
fn read_local_document(path: String) -> Result<serde_json::Value, String> {
    let document_path = PathBuf::from(&path);
    let metadata = fs::metadata(&document_path)
        .map_err(|_| "The selected document could not be read.".to_string())?;
    if !metadata.is_file() {
        return Err("Select a file, not a folder.".to_string());
    }
    if metadata.len() > MAX_DOCUMENT_BYTES {
        return Err(format!(
            "The selected document is larger than the {} MB local indexing limit.",
            MAX_DOCUMENT_BYTES / 1024 / 1024
        ));
    }
    let name = document_path
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| "The selected document needs a readable filename.".to_string())?
        .to_string();
    if !is_supported_document_name(&name) {
        return Err(
            "Choose a text, Markdown, CSV, JSON, YAML, HTML, RST, or log document.".to_string(),
        );
    }
    let content = fs::read_to_string(&document_path)
        .map_err(|_| "The selected document is not a readable UTF-8 text file.".to_string())?;
    let source_key = fs::canonicalize(&document_path)
        .unwrap_or_else(|_| document_path.clone())
        .to_string_lossy()
        .to_string();
    Ok(serde_json::json!({
        "name": name,
        "content": content,
        "source_key": format!("path:{source_key}"),
    }))
}

fn is_supported_document_name(name: &str) -> bool {
    let extension = PathBuf::from(name)
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    matches!(
        extension.as_str(),
        "txt"
            | "md"
            | "markdown"
            | "rst"
            | "csv"
            | "json"
            | "yaml"
            | "yml"
            | "html"
            | "htm"
            | "log"
    )
}

fn desktop_models_directory(_app: &tauri::App) -> anyhow::Result<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME").map(PathBuf::from).ok_or_else(|| {
            anyhow::anyhow!("could not determine the current user's home directory")
        })?;
        Ok(home
            .join("Library")
            .join("Application Support")
            .join("deepLocal")
            .join("models"))
    }

    #[cfg(not(target_os = "macos"))]
    {
        Ok(_app
            .path()
            .app_data_dir()
            .map_err(|error| anyhow::anyhow!(error))?
            .join("models"))
    }
}

async fn start_api(
    models_directory: PathBuf,
    listener: tokio::net::TcpListener,
    port: u16,
    runtime: RuntimeManager,
) {
    if let Err(error) = start_api_inner(models_directory, listener, port, runtime).await {
        eprintln!("deepLocal API failed: {error:#}");
    }
}

async fn start_api_inner(
    models_directory: PathBuf,
    listener: tokio::net::TcpListener,
    port: u16,
    runtime: RuntimeManager,
) -> anyhow::Result<()> {
    let mut config = DeepLocalConfig::default();
    config.models.directory = models_directory.clone();
    config.server.host = API_HOST.to_string();
    config.server.port = port;
    config.server.enable_cors = true;

    runtime.register_backend(Arc::new(MockBackend)).await;
    runtime
        .register_backend(Arc::new(LlamaCppBackend::from_env()))
        .await;
    register_local_gguf_models(&runtime, &config.models.directory).await?;

    let app = deeplocal_api::router_with_models_directory(
        runtime,
        true,
        config.search_filters,
        config.models.directory.clone(),
    );
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await?;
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
    if directory.exists() {
        collect_gguf_files_inner(directory, &mut files)?;
    }
    Ok(files)
}

fn collect_gguf_files_inner(directory: &PathBuf, files: &mut Vec<PathBuf>) -> anyhow::Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_gguf_files_inner(&path, files)?;
        } else if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| !name.starts_with("._"))
            && path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extension.eq_ignore_ascii_case("gguf"))
        {
            files.push(path);
        }
    }
    Ok(())
}

fn bundled_llama_server_name() -> &'static str {
    if cfg!(windows) {
        "llama-server.exe"
    } else {
        "llama-server"
    }
}

fn configure_llama_server(resources: &PathBuf) {
    let mut candidates = vec![resources.join("llama-runtime").join(bundled_llama_server_name())];
    if let Some(path) = std::env::var_os("DEEPLOCAL_LLAMA_SERVER") {
        candidates.push(PathBuf::from(path));
    }
    if let Some(path) = std::env::var_os("LLAMA_SERVER") {
        candidates.push(PathBuf::from(path));
    }
    candidates.extend([
        PathBuf::from("/opt/homebrew/bin/llama-server"),
        PathBuf::from("/usr/local/bin/llama-server"),
    ]);

    for candidate in candidates {
        if candidate.exists() {
            // SAFETY: This runs during single-threaded app setup before any model
            // loading occurs, so no concurrent environment reads depend on it yet.
            unsafe {
                std::env::set_var("LLAMA_SERVER", &candidate);
            }
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{bind_api_listener, bundled_llama_server_name, API_HOST, API_PORT};

    #[test]
    fn model_scan_ignores_appledouble_sidecars_in_nested_directories() {
        let root = std::env::temp_dir().join(format!(
            "deeplocal-gguf-scan-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("current time")
                .as_nanos()
        ));
        let nested = root.join("gemma");
        std::fs::create_dir_all(&nested).expect("create model directory");
        let model = nested.join("gemma.gguf");
        let sidecar = nested.join("._gemma.gguf");
        let upper = root.join("other.GGUF");
        std::fs::write(&model, b"GGUF").expect("write model");
        std::fs::write(&sidecar, b"metadata").expect("write sidecar");
        std::fs::write(&upper, b"GGUF").expect("write uppercase extension");

        let mut found = super::collect_gguf_files(&root).expect("scan model directory");
        found.sort();
        let mut expected = vec![model, upper];
        expected.sort();
        assert_eq!(found, expected);

        std::fs::remove_dir_all(root).expect("remove test directory");
    }

    #[test]
    fn bundled_llama_server_uses_platform_executable_name() {
        let expected = if cfg!(windows) {
            "llama-server.exe"
        } else {
            "llama-server"
        };
        assert_eq!(bundled_llama_server_name(), expected);
    }


    #[test]
    fn packaged_api_uses_the_documented_loopback_port() {
        assert_eq!(API_HOST, "127.0.0.1");
        assert_eq!(API_PORT, 14567);
    }

    #[tokio::test]
    async fn api_listener_reports_port_conflicts_without_falling_back() {
        let listener = bind_api_listener(API_HOST, 0)
            .await
            .expect("bind an available loopback port");
        let port = listener.local_addr().expect("read bound address").port();

        let error = bind_api_listener(API_HOST, port)
            .await
            .expect_err("the occupied port must not be replaced with a random port");
        let message = error.to_string();
        assert!(message.contains(&format!("{API_HOST}:{port}")));
        assert!(message.contains("Close the application using this port"));
    }
}
