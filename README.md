# deepLocal

deepLocal is an open-source, local-first AI workbench for downloading, managing,
chatting with, and serving GGUF models on your own computer.

It pairs a Rust local runtime with a React desktop-style UI. The goal is simple:
make local AI easier to run, inspect, and integrate without sending prompts or
model files to a remote service.

For architecture, packaging, release, and API details, see the
[technical documentation](docs/technical-data.md).

<img width="1432" height="745" alt="Image" src="https://github.com/user-attachments/assets/ebaddb08-39c0-4990-81f0-97d47dafa93b" />

## Install the packaged app

Desktop installers are currently published in separate releases by platform:

| Platform | Version | Download |
| --- | --- | --- |
| Windows x64 | v0.1.19 | [Windows installer (.exe)](https://github.com/petertzy/deepLocal/releases/download/v0.1.19/deepLocal_0.1.19_x64-setup.exe) |
| Linux x64 (Debian/Ubuntu) |v0.1.20 | [DEB package (.deb)](https://github.com/petertzy/deepLocal/releases/download/v0.1.20/deepLocal_0.1.20_amd64.deb) |
| Linux x64 (portable) |v0.1.20 | [AppImage](https://github.com/petertzy/deepLocal/releases/download/v0.1.20/deepLocal_0.1.20_amd64.AppImage) |
| macOS |v0.1.18 | [macOS release](https://github.com/petertzy/deepLocal/releases/download/v0.1.18/deepLocal-macos.dmg) |

## Features

- Search and download GGUF models from Hugging Face.
- Track download progress inline and cancel active downloads.
- Store downloaded models under `./models/`.
- Load local GGUF models through `llama.cpp`.
- Chat with loaded models in the browser UI.
- Render Markdown responses in chat.
- Expose an OpenAI-compatible local API at `http://127.0.0.1:14567/v1`.
- Keep Hugging Face tokens local to your machine.

## Quick Start

Install the latest macOS app:

```bash
curl -fsSL https://raw.githubusercontent.com/petertzy/deepLocal/main/scripts/install-macos.sh | bash
```

The installer downloads the latest GitHub Release, installs `deepLocal.app` to
`/Applications`, removes the macOS quarantine marker when possible, and opens
the app. macOS may ask for administrator permission when replacing or copying
the app into `/Applications`.

From the project root on macOS or Linux:

```bash
./scripts/start-dev.sh
```

The first macOS/Linux launch also performs a one-time setup. Node.js and
llama.cpp are installed under `.tools/`, Rust is installed for the current
user with rustup, and missing Linux compiler utilities are installed through
the detected system package manager. macOS may request confirmation for Apple
Command Line Tools; Linux may request the user's `sudo` password.

To install prerequisites without starting the app:

```bash
bash ./scripts/setup-unix.sh
```

On Windows PowerShell (recommended; works even when `.ps1` files are blocked):

```powershell
.\scripts\start-dev.cmd
```

The first Windows launch automatically sets up the required development tools:

- Node.js LTS is downloaded into the project's `.tools/node/` directory.
- Rust and Cargo are installed for the current user with the official `rustup`
  installer.
- Microsoft C++ Build Tools are installed if missing. Windows may show one
  administrator confirmation, and this larger installation can take several
  minutes.
- The newest official llama.cpp Windows CPU package for the system architecture is downloaded into
  `.tools/llama.cpp/`, including `llama-server.exe` for local GGUF chat.

To install the prerequisites without starting the app, run:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\setup-windows.ps1
```

Then open:

```text
http://127.0.0.1:5173/
```

The script starts both the backend and frontend and installs missing local
development dependencies on its first run.

Useful commands:

```bash
./scripts/start-dev.sh --restart
./scripts/start-dev.sh --stop
./scripts/start-dev.sh --build
./scripts/install-macos.sh
./scripts/package-macos-app.sh
./scripts/upload-new-app.sh
./scripts/uninstall-local.sh
DEEPLOCAL_SKIP_LLAMA_INSTALL=1 ./scripts/start-dev.sh
```

Windows commands:

```powershell
.\scripts\start-dev.cmd -Restart
.\scripts\start-dev.cmd -Stop
.\scripts\start-dev.cmd -Build
```

You can also run the PowerShell script directly when local script execution is
enabled:

```powershell
.\scripts\start-dev.ps1
```

Use `./scripts/uninstall-local.sh --remove-llama` to also remove Homebrew
`llama.cpp` after cleaning local project artifacts.

## Packaging A macOS App

Build a shareable Tauri macOS app from the project root:

```bash
./scripts/package-macos-app.sh
```

The script creates:

```text
dist/deepLocal.app
dist/deepLocal-macos.zip
```

When macOS allows disk image creation in the current environment, the script also
creates `dist/deepLocal-macos.dmg`.

The packaged app is a native Tauri shell around the existing React UI. It starts
the local Rust API inside the app process instead of opening a browser window.
When `LLAMA_SERVER` or `DEEPLOCAL_LLAMA_SERVER` is set, deepLocal uses that
binary. On macOS, the app also checks the common Homebrew locations
`/opt/homebrew/bin/llama-server` and `/usr/local/bin/llama-server`.

At runtime, the app stores user data under:

```text
~/Library/Application Support/deepLocal
```

That folder contains the SQLite database, logs, and downloaded models. The app
still binds only to `127.0.0.1` by default. Release builds are unsigned unless
you configure Apple Developer signing and notarization, so macOS Gatekeeper may
warn on first launch.

## Requirements

- Windows 10/11, macOS, or Linux. Use the platform-specific launcher above.
- Rust toolchain with Cargo (automatically installed on Windows).
- Node.js and npm (automatically installed project-locally on Windows).
- Microsoft C++ Build Tools with the Desktop C++ workload on Windows
  (automatically installed when missing).
- llama.cpp with `llama-server` (automatically installed project-locally on
  Windows).
- On Linux, a supported package manager: apt, dnf, yum, pacman, or zypper.
- On macOS, Apple Command Line Tools (the setup script prompts when missing).

If `llama-server` is already available in `PATH`, deepLocal uses it directly.

## Network Access

deepLocal binds the API to `127.0.0.1` by default, so only local apps on the same
computer can call it.

Advanced users can opt in to LAN access with either a CLI flag:

```bash
cargo run -p deeplocal -- serve --host 0.0.0.0
```

or a config file:

```toml
[server]
host = "0.0.0.0"
port = 14567
enable_cors = true
```

Binding beyond loopback (for example `0.0.0.0` or a LAN address) requires API
tokens: with no tokens configured, `serve` refuses to start on a non-loopback
host instead of exposing an open API. The only exception is the explicit
opt-in `auth.allow_unauthenticated_remote = true`, which prints a strong
warning and leaves the API open to the network. deepLocal also prints a
warning whenever a non-loopback bind is active. Only enable network exposure
on trusted networks, and prefer `127.0.0.1` for normal desktop use. See
[API Tokens and Scopes](#api-tokens-and-scopes) below.

## API Tokens and Scopes

On loopback with no tokens configured, nothing changes: local apps and the
desktop UI call the API without credentials, exactly as before. Configure at
least one token, or set `auth.require_auth = true`, and every route except
`GET /health` requires a token sent as `Authorization: Bearer <secret>` (the
`x-api-key` header is also accepted). Each client can have its own named
token, revoked independently of the others.

Create a token:

```bash
cargo run -p deeplocal -- token create --name laptop-app --scope inference
```

This prints the secret once. Store it with the client, and put only the
printed hash (or an environment variable name) in your config file:

```toml
[[auth.tokens]]
name = "laptop-app"
scopes = ["inference"]
secret_hash = "<sha256 hex printed by token create>"
# or: secret_env = "DEEPLOCAL_TOKEN_LAPTOP_APP"
```

Only SHA-256 hashes of token secrets are stored, in the config-backed token
list or in the local SQLite database. Plaintext secrets are never written to
disk by deepLocal and never logged. Tokens created at runtime through the
admin API are persisted (as hashes) and survive restarts; revoking a
config-defined token through the API lasts until the next restart, when the
config file is loaded again.

Scopes limit what a token can do. `admin` implies both other scopes.

| Scope | Endpoints |
| --- | --- |
| `inference` | `GET /v1/models`, `POST /v1/chat/completions` |
| `models` | `/runtime/*` model management, downloads, documents, chat state |
| `admin` | `/runtime/security/*` token management, model directory/filesystem actions, global search-filter and download-history changes |

Admin clients manage tokens:

```text
GET  /runtime/security/status          active connections, tokens, recent auth failures, limits
GET  /runtime/security/tokens          list tokens (no secrets, no hashes)
POST /runtime/security/tokens          create {name, scopes, expires_at?}; secret returned once
POST /runtime/security/tokens/revoke   revoke {id}; other tokens unaffected
```

The status endpoint shows the active connection count and the most recent
authentication failures (reason, token name when identified, and remote
address). It never includes token secrets or hashes.

Failures use one consistent JSON envelope so clients can handle them
uniformly:

```json
{ "error": { "message": "Invalid or missing API token.", "type": "authentication_error", "code": "unauthorized" } }
```

Missing, invalid, revoked, and expired tokens all return `401`
`unauthorized` with the same message, so responses do not reveal which case
occurred. A valid token without the required scope returns `403`
`insufficient_scope`. Rate-limited requests return `429` `rate_limited` with
a `Retry-After` header.

Request limits are configurable under `[server]`:

```toml
max_requests_per_minute = 600
max_concurrent_requests = 32
max_request_body_bytes = 0
```

`0` disables a limit (request body size then keeps the framework default of
2 MiB). Rate limiting is per remote address and resets on restart.

Security limitations to know before exposing the API:

- Traffic is plain HTTP with no TLS. Anyone who can observe the network path
  can read prompts, responses, and bearer tokens. Use only on trusted LANs or
  behind a TLS-terminating proxy, and rotate tokens you suspect were seen.
- A bearer token is a full credential for its scopes: anyone holding it can
  impersonate that client until it is revoked or expires.
- With authentication disabled on loopback, any local process can call the
  API. That is the documented local trust model, not a boundary against
  other software on the same machine.
- The desktop UI does not send API tokens. It assumes the trusted loopback
  setup; when authentication is enabled for LAN clients, use API clients
  (curl, SDKs) from other machines and keep the UI on the host itself.
- Revocation is immediate in the running server. Tokens defined in the
  config file return on restart unless removed from the file.

## Local API

Base URL:

```text
http://127.0.0.1:14567/v1
```

Endpoints:

```text
GET  /v1/models
POST /v1/chat/completions
```

Example:

```bash
curl http://127.0.0.1:14567/v1/chat/completions \
  -H 'content-type: application/json' \
  -d '{
    "model": "your-loaded-model-id",
    "messages": [
      { "role": "user", "content": "Explain deepLocal in one sentence." }
    ]
  }'
```

Load a model in the UI first, then use that model ID in API calls.

Python with the OpenAI SDK:

```python
from openai import OpenAI

client = OpenAI(
    base_url="http://127.0.0.1:14567/v1",
    api_key="not-needed",
)

response = client.chat.completions.create(
    model="your-loaded-model-id",
    messages=[
        {"role": "user", "content": "Explain deepLocal in one sentence."},
    ],
)

print(response.choices[0].message.content)
```

JavaScript or TypeScript with the OpenAI SDK:

```ts
import OpenAI from "openai";

const client = new OpenAI({
  baseURL: "http://127.0.0.1:14567/v1",
  apiKey: "not-needed",
});

const response = await client.chat.completions.create({
  model: "your-loaded-model-id",
  messages: [
    { role: "user", content: "Explain deepLocal in one sentence." },
  ],
});

console.log(response.choices[0]?.message?.content);
```

## Hugging Face Access

Public model downloads work without a token. Gated models require a Hugging Face
token with read access and license acceptance for the exact repository.

You can paste the token in the Settings page or set `HF_TOKEN` /
`HUGGINGFACE_TOKEN` before starting the backend. Tokens are not stored in this
repository.

Use **Settings > Check Token** to validate a token and view its account. In
**Models** search results, click **Check access** next to a model to check that
exact repository and file. It uses your configured token, or checks anonymous
access when no token is set. Each search row also links directly to its
Hugging Face repository for reviewing files, licenses, or requesting access. No
repository name or filename needs to be entered manually.

The desktop UI remembers the last open page, search results, sorting, form
drafts, diagnostics, chat drafts, and scroll positions across navigation,
refreshes, and app restarts. Changing the token clears previous access results
so they can be checked again with the new credentials.

Recommended token setup:

- Use a fine-grained Hugging Face access token.
- Grant read access only.
- Add access to the exact gated repositories you want to download.
- Do not grant write access for deepLocal downloads.

## Search Filters

Hugging Face GGUF search uses a safe default blocked-keyword policy to hide
models whose repository or file names match configured terms. You can inspect
the active policy and add custom blocked keywords from the Settings page.

Advanced users can customize the startup policy in a config file:

```toml
[search_filters]
blocked_keywords = ["nsfw", "uncensored", "custom-term"]
```

Keep the safe defaults unless you intentionally want to change what appears in
model search results.

## Project Layout

```text
apps/
  cli/          Command-line entry point
  desktop/      React desktop-style UI

crates/
  api/          HTTP routes and OpenAI-compatible endpoints
  core/         Shared domain types and traits
  hardware/     Local hardware detection
  runtime/      Model runtime manager and backend adapters
  storage/      SQLite persistence

config/         Example runtime configuration
scripts/        Development helper scripts
```

## Contributing

Contributions are welcome. A good first path is:

1. Read [CONTRIBUTING.md](./CONTRIBUTING.md).
2. Run `./scripts/start-dev.sh`.
3. Pick an open issue with clear acceptance criteria.
4. Keep pull requests small and focused.

Useful local checks:

```bash
cargo check
cargo test
./scripts/start-dev.sh --build
```

Do not commit downloaded models, tokens, local databases, `target/`,
`node_modules/`, or build output.

## License

deepLocal is released under the [MIT License](./LICENSE).
