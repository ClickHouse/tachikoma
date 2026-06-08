pub mod credentials;
pub mod profile;

use std::net::IpAddr;

use crate::Result;
use crate::config::Config;
use crate::ssh::SshClient;
use crate::tart::TartRunner;

use base64::Engine;
use credentials::{CredentialSource, resolve_credentials, resolve_supplementary_credentials};

/// Encode a value as base64, suitable for safe shell injection via `echo <b64> | base64 -d`.
fn b64(data: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(data.as_bytes())
}

/// Extract all env var key-value pairs from `mcpServers[*].env` in a settings.json value.
/// Returns a deduplicated list of `(key, value)` pairs sorted by key name.
/// If the same key appears in multiple MCP servers, the last one encountered wins.
fn extract_mcp_env_vars(settings: &serde_json::Value) -> Vec<(String, String)> {
    let mut env_map = std::collections::BTreeMap::new();

    if let Some(servers) = settings.get("mcpServers").and_then(|v| v.as_object()) {
        for (_server_name, server_config) in servers {
            if let Some(env) = server_config.get("env").and_then(|v| v.as_object()) {
                for (key, value) in env {
                    if let Some(val_str) = value.as_str() {
                        env_map.insert(key.clone(), val_str.to_string());
                    }
                }
            }
        }
    }

    env_map.into_iter().collect()
}

/// Run a command in the VM via tart exec, returning Ok/Err.
async fn tart_exec(tart: &dyn TartRunner, vm_name: &str, cmd: &str) -> Result<String> {
    let output = tart
        .exec(
            vm_name,
            vec!["bash".to_string(), "-c".to_string(), cmd.to_string()],
        )
        .await?;

    if output.exit_code != 0 {
        return Err(crate::TachikomaError::Provision(format!(
            "Command failed (exit {}): {}",
            output.exit_code,
            output.stderr.trim()
        )));
    }

    Ok(output.stdout)
}

/// Provision a freshly booted VM with SSH keys, credentials, git config, and Claude setup.
/// Uses tart exec for initial provisioning (SSH isn't available until keys are injected).
#[allow(clippy::too_many_arguments)]
pub async fn provision_vm(
    tart: &dyn TartRunner,
    ssh: &dyn SshClient,
    ip: IpAddr,
    vm_name: &str,
    branch: &str,
    repo_root: &std::path::Path,
    config: &Config,
    on_status: &dyn Fn(&str),
) -> Result<()> {
    // 1. Inject host SSH public key so SSH works for subsequent connections
    on_status("Injecting SSH keys...");
    inject_ssh_key(tart, vm_name, &config.ssh_user).await?;

    // 2. Mount virtiofs shares and set up git environment
    on_status("Mounting shared directories...");
    mount_and_configure_git(tart, vm_name, branch).await?;

    // 3. Set TACHIKOMA=1 in shell profile
    on_status("Configuring environment...");
    tart_exec(tart, vm_name, "echo 'export TACHIKOMA=1' >> ~/.profile")
        .await
        .map_err(|e| {
            crate::TachikomaError::Provision(format!("Failed to set TACHIKOMA env: {e}"))
        })?;

    // 4. Set git user config (two independent calls — run concurrently)
    let _ = tokio::join!(
        tart_exec(tart, vm_name, "git config --global user.name 'Tachikoma'"),
        tart_exec(
            tart,
            vm_name,
            "git config --global user.email 'tachikoma@localhost'"
        ),
    );

    // 5. Resolve and inject credentials
    on_status("Injecting credentials...");
    let creds = resolve_credentials(
        config.credential_command.as_deref(),
        config.api_key_command.as_deref(),
    )
    .await;

    tracing::info!("Credential source: {}", creds.label());
    if creds.is_none() {
        tracing::warn!("No credentials found. Claude will not be able to authenticate in the VM.");
    }

    if config.credential_proxy {
        // Proxy mode: redirect Claude Code to the host proxy.
        //
        // ANTHROPIC_BASE_URL tells Claude Code where to send requests.
        // ANTHROPIC_API_KEY must be non-empty or Claude Code refuses to start
        // ("Not logged in"). The proxy strips this placeholder header and
        // replaces it with real credentials before forwarding to Anthropic —
        // so this value never reaches the real API.
        let proxy_url = format!(
            "http://{}:{}",
            config.credential_proxy_bind, config.credential_proxy_port
        );
        tracing::info!("credential_proxy enabled — injecting ANTHROPIC_BASE_URL={proxy_url}");
        // The proxy doubles as a general-purpose HTTP/HTTPS forward proxy,
        // so tools like curl, apt, and npm can reach the internet even when
        // the macOS Application Firewall blocks direct VM traffic.
        let profile = format!(
            "export ANTHROPIC_BASE_URL='{proxy_url}'\nexport ANTHROPIC_API_KEY='tachikoma-proxy'\nexport OPENAI_BASE_URL='{proxy_url}/openai/v1'\nexport CODEX_API_KEY='tachikoma-proxy'\nexport HTTP_PROXY='{proxy_url}'\nexport HTTPS_PROXY='{proxy_url}'\nexport http_proxy='{proxy_url}'\nexport https_proxy='{proxy_url}'\nexport NO_PROXY='localhost,127.0.0.1'\nexport no_proxy='localhost,127.0.0.1'\n"
        );
        inject_profile_line(tart, vm_name, &profile)
            .await
            .map_err(|e| {
                crate::TachikomaError::Provision(format!("Failed to inject proxy env vars: {e}"))
            })?;
    } else {
        inject_credentials(tart, vm_name, &creds).await?;
    }

    // 5b. Inject supplementary credentials (MCP OAuth etc.) if available
    if let Some(supplementary) = resolve_supplementary_credentials().await {
        let encoded = b64(&supplementary);
        tart_exec(
            tart,
            vm_name,
            &format!(
                "mkdir -p ~/.claude && echo {encoded} | base64 -d > ~/.claude/.credentials.json"
            ),
        )
        .await
        .ok();
        tracing::info!("Injected supplementary credentials (MCP OAuth)");
    }

    // 6. Sync gh CLI auth if enabled
    if config.sync_gh_auth {
        on_status("Syncing GitHub CLI auth...");
        inject_gh_auth(tart, vm_name).await;
    }

    // 7. Install Claude, link host config, and complete first-run initialization
    on_status("Installing Claude Code...");
    install_claude(tart, vm_name).await?;
    on_status("Linking host configuration...");
    link_host_claude_config(tart, vm_name, repo_root, config).await;

    // 7b. Install Codex if enabled
    if config.install_codex {
        on_status("Installing Codex CLI...");
        install_codex(tart, vm_name, config).await?;
    }

    // 8. Run profile scripts
    on_status("Running provisioning scripts...");
    let config_dir = crate::state::FileStateStore::default_path();
    let profiles = profile::discover_profiles(&config_dir, None, &config.provision_scripts).await?;

    for script in &profiles {
        let script_content = tokio::fs::read_to_string(script).await.map_err(|e| {
            crate::TachikomaError::Provision(format!(
                "Failed to read profile script {}: {e}",
                script.display()
            ))
        })?;

        tart_exec(tart, vm_name, &script_content)
            .await
            .map_err(|e| {
                crate::TachikomaError::Provision(format!(
                    "Profile script {} failed: {e}",
                    script.display()
                ))
            })?;
    }

    // 9. Verify SSH connectivity now works
    on_status("Verifying SSH connectivity...");
    let user = &config.ssh_user;
    if let Err(e) = ssh.check_connection(ip, user).await {
        tracing::warn!("SSH verification failed after provisioning: {e}");
    }

    tracing::info!("VM '{vm_name}' provisioned successfully");
    Ok(())
}

/// Mount virtiofs shares inside the VM and configure git environment.
async fn mount_and_configure_git(tart: &dyn TartRunner, vm_name: &str, branch: &str) -> Result<()> {
    // Mount the virtiofs automount point
    tart_exec(
        tart,
        vm_name,
        "sudo mkdir -p /mnt/tachikoma && sudo mount -t virtiofs com.apple.virtio-fs.automount /mnt/tachikoma",
    )
    .await
    .map_err(|e| {
        crate::TachikomaError::Provision(format!("Failed to mount virtiofs: {e}"))
    })?;

    // Symlink for convenience
    tart_exec(tart, vm_name, "ln -sf /mnt/tachikoma/code ~/code")
        .await
        .ok();

    // Determine GIT_DIR: for linked worktrees, the code mount has a .git FILE (not dir)
    // containing "gitdir: /host/path/.git/worktrees/<name>".  We extract <name> and
    // verify that the corresponding directory exists in the mounted dotgit share.
    // We cannot use the branch name directly because git names the worktree entry after
    // the target directory (e.g. "myrepo-feature-x"), not the branch ("feature-x").
    let git_dir_check = "gitfile=$(cat /mnt/tachikoma/code/.git 2>/dev/null); \
         worktree_name=$(echo \"$gitfile\" | sed -n 's|.*worktrees/||p' | tr -d '\\r\\n'); \
         if [ -n \"$worktree_name\" ] && [ -d \"/mnt/tachikoma/dotgit/worktrees/$worktree_name\" ]; then \
           echo \"worktree:$worktree_name\"; \
         else \
           echo main; \
         fi";
    let git_type = tart_exec(tart, vm_name, git_dir_check)
        .await
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "main".to_string());

    // For linked worktrees: the code mount contains a .git FILE with content:
    //   gitdir: /Users/dev/myrepo/.git/worktrees/<name>
    // That host path does not exist inside the VM. Instead of rewriting the shared .git
    // file (which would corrupt the host copy — issue #24), create a symlink inside the VM
    // at that exact host path, pointing to the VM-local dotgit worktree directory.
    //
    // Git reads the .git file, gets the host-format path, then resolves the symlink to
    // /mnt/tachikoma/dotgit/worktrees/<name> — which does exist in the VM.
    // git uses realpath() internally so `commondir: ../../` resolves correctly too.
    //
    // The .git file is NEVER modified, so the host copy remains valid.
    // No global GIT_DIR export (that breaks `git clone` for plugins — issue #18).
    if let Some(worktree_name) = git_type.strip_prefix("worktree:") {
        let symlink_cmd = format!(
            "host_gitdir=$(sed 's/^gitdir: //' /mnt/tachikoma/code/.git | tr -d '\\r\\n'); \
             sudo mkdir -p \"$(dirname \"$host_gitdir\")\"; \
             sudo ln -sfn \"/mnt/tachikoma/dotgit/worktrees/{worktree_name}\" \"$host_gitdir\""
        );
        tart_exec(tart, vm_name, &symlink_cmd).await.map_err(|e| {
            crate::TachikomaError::Provision(format!(
                "Failed to create worktree git symlink in VM: {e}"
            ))
        })?;
        tracing::info!(
            "Created VM symlink for worktree '{worktree_name}' (host .git file unchanged)"
        );
    }
    // For main worktrees, .git is a directory — no rewrite or symlink needed.

    // Only cd into the code directory — no global GIT_DIR or GIT_WORK_TREE exports
    tart_exec(tart, vm_name, "echo 'cd /mnt/tachikoma/code' >> ~/.profile")
        .await
        .map_err(|e| crate::TachikomaError::Provision(format!("Failed to set profile: {e}")))?;

    // Set VM hostname to branch slug so shell prompt shows admin@<branch>
    let hostname = crate::branch_slug(branch);
    if !hostname.is_empty() {
        let set_hostname = format!(
            "sudo hostnamectl set-hostname {hostname} 2>/dev/null || sudo hostname {hostname} 2>/dev/null || true; \
             grep -q ' {hostname}$' /etc/hosts || echo '127.0.1.1 {hostname}' | sudo tee -a /etc/hosts >/dev/null"
        );
        tart_exec(tart, vm_name, &set_hostname).await.ok();
        tracing::info!("Set VM hostname to '{hostname}'");
    }

    // Mark the directory as safe for git
    tart_exec(
        tart,
        vm_name,
        "git config --global --add safe.directory /mnt/tachikoma/code",
    )
    .await
    .ok();

    tracing::info!("Mounted virtiofs shares and configured git for branch '{branch}'");
    Ok(())
}

/// Install Claude Code in the VM and replicate host settings.
pub(crate) async fn install_claude(tart: &dyn TartRunner, vm_name: &str) -> Result<()> {
    // Skip install if Claude is already present (e.g. from a golden image).
    if let Ok(out) = tart_exec(
        tart,
        vm_name,
        "command -v ~/.local/bin/claude || command -v claude || true",
    )
    .await
        && !out.trim().is_empty()
    {
        tracing::info!(
            "Claude already installed at {}, skipping install",
            out.trim()
        );
        return Ok(());
    }

    // Source ~/.profile first so HTTP_PROXY/HTTPS_PROXY are available
    // (tart exec doesn't run a login shell, so env vars from provisioning
    // steps aren't visible unless we explicitly source the profile).
    tart_exec(
        tart,
        vm_name,
        "source ~/.profile 2>/dev/null; curl -fsSL https://claude.ai/install.sh | bash",
    )
    .await
    .map_err(|e| crate::TachikomaError::Provision(format!("Failed to install Claude: {e}")))?;

    // Verify installation and complete first-run initialization.
    // Running a non-interactive command creates Claude's runtime state files
    // so the interactive TUI doesn't show a first-run/login screen.
    match tart_exec(
        tart,
        vm_name,
        "source ~/.profile 2>/dev/null; ~/.local/bin/claude --version",
    )
    .await
    {
        Ok(version) => tracing::info!("Claude installed: {}", version.trim()),
        Err(e) => tracing::warn!("Claude install verification failed: {e}"),
    }
    // Source ~/.profile to pick up ANTHROPIC_API_KEY, then run a non-interactive
    // command to complete first-run initialization and verify auth works.
    tart_exec(
        tart,
        vm_name,
        "source ~/.profile && ~/.local/bin/claude -p 'respond with ok' --dangerously-skip-permissions 2>/dev/null || true",
    )
    .await
    .ok();

    // Mark onboarding as complete in ~/.claude.json so the interactive TUI
    // doesn't show the welcome/theme-picker wizard on first launch.
    // The claude -p run above creates ~/.claude.json but doesn't set these flags.
    tart_exec(
        tart,
        vm_name,
        r#"python3 -c "
import json, os
p = os.path.expanduser('~/.claude.json')
d = {}
if os.path.exists(p):
    with open(p) as f: d = json.load(f)
d['hasCompletedOnboarding'] = True
d['numStartups'] = d.get('numStartups', 0) + 1
with open(p, 'w') as f: json.dump(d, f)
""#,
    )
    .await
    .ok();

    Ok(())
}

/// Install Codex CLI in the VM (requires Node.js).
pub(crate) async fn install_codex(
    tart: &dyn TartRunner,
    vm_name: &str,
    config: &Config,
) -> Result<()> {
    // Skip install if Codex is already present (e.g. from a golden image).
    // Still write the per-VM ~/.codex/config.toml below if credential_proxy is on.
    let already_installed =
        if let Ok(out) = tart_exec(tart, vm_name, "command -v codex || true").await {
            !out.trim().is_empty()
        } else {
            false
        };

    if already_installed {
        tracing::info!("Codex already installed, skipping install");
    } else {
        // Install Node.js 22.x
        tart_exec(
            tart,
            vm_name,
            "source ~/.profile 2>/dev/null; curl -fsSL https://deb.nodesource.com/setup_22.x | sudo -E bash - && sudo -E apt-get install -y nodejs",
        )
        .await
        .map_err(|e| {
            crate::TachikomaError::Provision(format!("Failed to install Node.js: {e}"))
        })?;

        // Install Codex CLI via npm
        tart_exec(
            tart,
            vm_name,
            "source ~/.profile 2>/dev/null; sudo -E npm install -g @openai/codex",
        )
        .await
        .map_err(|e| crate::TachikomaError::Provision(format!("Failed to install Codex: {e}")))?;

        // Verify installation (log result, don't fail)
        match tart_exec(
            tart,
            vm_name,
            "source ~/.profile 2>/dev/null; codex --version",
        )
        .await
        {
            Ok(version) => tracing::info!("Codex installed: {}", version.trim()),
            Err(e) => tracing::warn!("Codex install verification failed: {e}"),
        }
    }

    // Always write the per-VM config even when the binary was pre-installed,
    // because the proxy URL is per-VM (bind address + port).
    if config.credential_proxy {
        let proxy_url = format!(
            "http://{}:{}",
            config.credential_proxy_bind, config.credential_proxy_port
        );
        let codex_config = format!(
            "model_provider = \"tachikoma\"\n\n[model_providers.tachikoma]\nname = \"Tachikoma Proxy\"\nbase_url = \"{proxy_url}/openai/v1\"\nenv_key = \"CODEX_API_KEY\"\n"
        );
        let encoded = b64(&codex_config);
        tart_exec(
            tart,
            vm_name,
            &format!("mkdir -p ~/.codex && echo {encoded} | base64 -d > ~/.codex/config.toml"),
        )
        .await
        .map_err(|e| {
            crate::TachikomaError::Provision(format!("Failed to write Codex config: {e}"))
        })?;
        tracing::info!("Wrote ~/.codex/config.toml pointing to tachikoma proxy");
    }

    Ok(())
}

/// Symlink mounted host Claude subdirectories into the VM's ~/.claude.
/// Only safe, non-sensitive directories are mounted (rules, agents, plugins, skills, project memory).
async fn link_host_claude_config(
    tart: &dyn TartRunner,
    vm_name: &str,
    repo_root: &std::path::Path,
    config: &Config,
) {
    tart_exec(tart, vm_name, "mkdir -p ~/.claude").await.ok();

    // Each subdir is mounted as its own virtiofs share: /mnt/tachikoma/claude-<name>
    for subdir in &config.share_claude_dirs {
        let mount = format!("/mnt/tachikoma/claude-{subdir}");
        tart_exec(
            tart,
            vm_name,
            &format!("[ -d {mount} ] && ln -sf {mount} ~/.claude/{subdir}"),
        )
        .await
        .ok();
    }

    // Symlink project memory (MEMORY.md) if mounted.
    // Claude Code stores project data at ~/.claude/projects/<slug>/ where
    // <slug> is the repo root path with / replaced by - (e.g. -Users-rahul-projects-foo).
    let project_slug = crate::path_slug(repo_root);
    let project_dir = format!("~/.claude/projects/{project_slug}");
    tart_exec(
        tart,
        vm_name,
        &format!(
            "if [ -d /mnt/tachikoma/claude-memory ]; then \
                mkdir -p {project_dir} && \
                ln -sf /mnt/tachikoma/claude-memory {project_dir}/memory; \
            fi"
        ),
    )
    .await
    .ok();

    // Inject host settings.json (read from host filesystem, not mount, since
    // settings.json contains fields we need to strip before writing).
    inject_host_claude_settings(tart, vm_name, config).await;

    tracing::info!("Linked host Claude config into VM");
}

/// Read host's ~/.claude/settings.json, strip host-specific fields, inject into VM.
/// When `config.sync_mcp_servers` is true (default), `mcpServers` is preserved in the
/// injected settings and each server's `env` vars are also exported into `~/.profile`.
/// When false, `mcpServers` is stripped entirely.
async fn inject_host_claude_settings(tart: &dyn TartRunner, vm_name: &str, config: &Config) {
    let settings_path = match dirs::home_dir() {
        Some(h) => h.join(".claude").join("settings.json"),
        None => return,
    };

    let contents = match tokio::fs::read_to_string(&settings_path).await {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            tracing::warn!("Failed to read host ~/.claude/settings.json: {e}");
            return;
        }
    };

    let mut parsed = match serde_json::from_str::<serde_json::Value>(&contents) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("Host ~/.claude/settings.json contains invalid JSON, skipping: {e}");
            return;
        }
    };

    // Extract MCP env vars before any stripping, while mcpServers is still present.
    let mcp_env_vars = if config.sync_mcp_servers {
        extract_mcp_env_vars(&parsed)
    } else {
        vec![]
    };

    // Strip host-specific fields.
    if let Some(obj) = parsed.as_object_mut() {
        obj.remove("hooks");
        obj.remove("statusLine");

        if !config.sync_mcp_servers {
            obj.remove("mcpServers");
        }

        if let Some(perms) = obj.get_mut("permissions")
            && let Some(deny) = perms.get_mut("deny")
            && let Some(arr) = deny.as_array_mut()
        {
            arr.retain(|v| {
                v.as_str()
                    .map(|s| !s.contains("~/Library/"))
                    .unwrap_or(true)
            });
        }
    }

    let cleaned = match serde_json::to_string(&parsed) {
        Ok(s) => s,
        Err(_) => return,
    };

    let encoded = b64(&cleaned);
    tart_exec(
        tart,
        vm_name,
        &format!("echo {encoded} | base64 -d > ~/.claude/settings.json"),
    )
    .await
    .ok();

    // Also inject each MCP server's env vars into ~/.profile so they are available
    // in the shell environment (belt-and-suspenders alongside the settings.json copy).
    // Skip this when credential_proxy is enabled — the proxy supplies Anthropic auth,
    // so injecting ANTHROPIC_API_KEY / CLAUDE_CODE_OAUTH_TOKEN here would be redundant
    // and would undermine the zero-credentials-in-VM guarantee.
    for (key, value) in &mcp_env_vars {
        if config.credential_proxy
            && matches!(
                key.as_str(),
                "ANTHROPIC_API_KEY" | "CLAUDE_CODE_OAUTH_TOKEN" | "ANTHROPIC_BASE_URL"
            )
        {
            tracing::info!(
                "credential_proxy enabled — skipping MCP env var {key} to keep VM credential-free"
            );
            continue;
        }
        if !is_valid_mcp_env_name(key) {
            tracing::warn!("Skipping invalid MCP env var name: {key}");
            continue;
        }
        // Single-quote the value with proper POSIX escaping for shell safety.
        let escaped_value = value.replace('\'', "'\\''");
        let line = format!("export {key}='{escaped_value}'\n");
        if let Err(e) = inject_profile_line(tart, vm_name, &line).await {
            tracing::warn!("Failed to inject MCP env var {key}: {e}");
        }
    }

    if !mcp_env_vars.is_empty() {
        tracing::info!(
            "Injected {} MCP env var(s) into VM profile",
            mcp_env_vars.len()
        );
    }
}

/// Sync the host's gh CLI auth config into the VM.
/// Reads ~/.config/gh/hosts.yml from the host, injects it into the VM, and installs gh CLI if absent.
async fn inject_gh_auth(tart: &dyn TartRunner, vm_name: &str) {
    let hosts_path = match dirs::home_dir() {
        Some(h) => h.join(".config").join("gh").join("hosts.yml"),
        None => return,
    };

    let contents = match tokio::fs::read_to_string(&hosts_path).await {
        Ok(c) => c,
        Err(_) => {
            tracing::debug!("No gh hosts.yml found on host, skipping gh auth sync");
            return;
        }
    };

    let encoded = b64(&contents);

    // Install gh CLI if not present, then inject hosts.yml
    let cmd = format!(
        "command -v gh >/dev/null 2>&1 || \
         (type -p curl >/dev/null || sudo apt-get install -y curl 2>/dev/null; \
          curl -fsSL https://cli.github.com/packages/githubcli-archive-keyring.gpg | sudo dd of=/usr/share/keyrings/githubcli-archive-keyring.gpg 2>/dev/null && \
          echo \"deb [arch=$(dpkg --print-architecture) signed-by=/usr/share/keyrings/githubcli-archive-keyring.gpg] https://cli.github.com/packages stable main\" | sudo tee /etc/apt/sources.list.d/github-cli.list >/dev/null && \
          sudo apt-get update -qq 2>/dev/null && sudo apt-get install -y gh 2>/dev/null) || true; \
         mkdir -p ~/.config/gh && echo {encoded} | base64 -d > ~/.config/gh/hosts.yml && chmod 600 ~/.config/gh/hosts.yml"
    );

    match tart_exec(tart, vm_name, &cmd).await {
        Ok(_) => tracing::info!("Synced gh CLI auth into VM"),
        Err(e) => tracing::warn!("Failed to sync gh auth: {e}"),
    }
}

/// Ensure a tachikoma-specific SSH key pair exists on the host, generating one if needed.
async fn ensure_tachikoma_key() -> Result<std::path::PathBuf> {
    let key_path = crate::ssh::tachikoma_key_path().ok_or_else(|| {
        crate::TachikomaError::Provision("Cannot determine home directory".to_string())
    })?;
    let pub_path = key_path.with_extension("pub");

    if !pub_path.exists() {
        tracing::info!("Generating SSH key pair at {}", key_path.display());

        // Ensure ~/.ssh exists with correct permissions
        if let Some(ssh_dir) = key_path.parent() {
            tokio::fs::create_dir_all(ssh_dir).await.map_err(|e| {
                crate::TachikomaError::Provision(format!("Failed to create ~/.ssh: {e}"))
            })?;
        }

        let output = tokio::process::Command::new("ssh-keygen")
            .args([
                "-t",
                "ed25519",
                "-f",
                &key_path.display().to_string(),
                "-N",
                "",
                "-C",
                "tachikoma",
            ])
            .output()
            .await
            .map_err(|e| {
                crate::TachikomaError::Provision(format!("Failed to run ssh-keygen: {e}"))
            })?;

        if !output.status.success() {
            // A parallel invocation may have created the key concurrently — check again.
            if pub_path.exists() {
                return Ok(key_path);
            }
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(crate::TachikomaError::Provision(format!(
                "ssh-keygen failed: {stderr}"
            )));
        }
    }

    Ok(key_path)
}

/// Inject the host's SSH public key into the VM's authorized_keys.
async fn inject_ssh_key(tart: &dyn TartRunner, vm_name: &str, user: &str) -> Result<()> {
    // Ensure tachikoma key exists (generate if needed), then use it
    let tachikoma_key = ensure_tachikoma_key().await?;
    let pub_path = tachikoma_key.with_extension("pub");

    let pub_key = tokio::fs::read_to_string(&pub_path).await.map_err(|e| {
        crate::TachikomaError::Provision(format!(
            "Failed to read tachikoma public key {}: {e}",
            pub_path.display()
        ))
    })?;

    let pub_key = pub_key.trim().to_string();
    if pub_key.is_empty() {
        return Err(crate::TachikomaError::Provision(
            "Tachikoma public key is empty".to_string(),
        ));
    };

    let escaped = pub_key.replace('\'', "'\\''");
    let home_dir = if user == "root" {
        "/root".to_string()
    } else {
        format!("/home/{user}")
    };

    tart_exec(
        tart,
        vm_name,
        &format!(
            "mkdir -p {home_dir}/.ssh && echo '{escaped}' >> {home_dir}/.ssh/authorized_keys && chmod 700 {home_dir}/.ssh && chmod 600 {home_dir}/.ssh/authorized_keys"
        ),
    )
    .await
    .map_err(|e| {
        crate::TachikomaError::Provision(format!("Failed to inject SSH key: {e}"))
    })?;

    Ok(())
}

/// Inject a line into ~/.profile using base64 encoding to avoid shell escaping issues.
pub(crate) async fn inject_profile_line(
    tart: &dyn TartRunner,
    vm_name: &str,
    line: &str,
) -> Result<()> {
    let encoded = b64(line);
    tart_exec(
        tart,
        vm_name,
        &format!("echo {encoded} | base64 -d >> ~/.profile"),
    )
    .await
    .map(|_| ())
}

/// Validate that an env var name is safe for proxy/system env vars (uppercase only: A-Z, 0-9, _).
fn is_valid_env_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        && !name.as_bytes()[0].is_ascii_digit()
}

/// Validate that an env var name is safe for MCP server env vars.
/// More permissive than `is_valid_env_name`: allows lowercase letters since
/// MCP server configs authored by third parties often use mixed-case names.
/// Follows POSIX: `[a-zA-Z_][a-zA-Z0-9_]*`
fn is_valid_mcp_env_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphabetic() || b.is_ascii_digit() || b == b'_')
        && !name.as_bytes()[0].is_ascii_digit()
}

async fn inject_credentials(
    tart: &dyn TartRunner,
    vm_name: &str,
    creds: &CredentialSource,
) -> Result<()> {
    match creds {
        CredentialSource::Keychain(key) => {
            let escaped = key.replace('\'', "'\\''");
            inject_profile_line(
                tart,
                vm_name,
                &format!("export ANTHROPIC_API_KEY='{escaped}'\n"),
            )
            .await
            .map_err(|e| {
                crate::TachikomaError::Provision(format!("Failed to inject keychain API key: {e}"))
            })?;
        }
        CredentialSource::File(data) => {
            let encoded = b64(data);
            tart_exec(
                tart,
                vm_name,
                &format!(
                    "mkdir -p ~/.claude && echo {encoded} | base64 -d > ~/.claude/.credentials.json"
                ),
            )
            .await
            .map_err(|e| {
                crate::TachikomaError::Provision(format!("Failed to inject credentials: {e}"))
            })?;
        }
        CredentialSource::EnvVar(token) | CredentialSource::Command(token) => {
            let escaped = token.replace('\'', "'\\''");
            inject_profile_line(
                tart,
                vm_name,
                &format!("export CLAUDE_CODE_OAUTH_TOKEN='{escaped}'\n"),
            )
            .await
            .map_err(|e| {
                crate::TachikomaError::Provision(format!("Failed to inject OAuth token: {e}"))
            })?;
        }
        CredentialSource::ApiKey(key) | CredentialSource::ApiKeyCommand(key) => {
            let escaped = key.replace('\'', "'\\''");
            inject_profile_line(
                tart,
                vm_name,
                &format!("export ANTHROPIC_API_KEY='{escaped}'\n"),
            )
            .await
            .map_err(|e| {
                crate::TachikomaError::Provision(format!("Failed to inject API key: {e}"))
            })?;
        }
        CredentialSource::ProxyEnv { vars, .. } => {
            for (key, value) in vars {
                if !is_valid_env_name(key) {
                    tracing::warn!("Skipping invalid env var name: {key}");
                    continue;
                }
                let escaped = value.replace('\'', "'\\''");
                inject_profile_line(tart, vm_name, &format!("export {key}='{escaped}'\n"))
                    .await
                    .ok();
            }
        }
        CredentialSource::None => {
            tracing::warn!("No credentials found. Claude may not authenticate in the VM.");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PartialConfig;
    use crate::ssh::MockSshClient;
    use crate::tart::MockTartRunner;
    use crate::tart::types::ExecOutput;
    use std::net::Ipv4Addr;
    use std::path::Path;
    use std::sync::Mutex;

    // Serialize tests that mutate the HOME environment variable to avoid races.
    static HOME_LOCK: Mutex<()> = Mutex::new(());

    fn test_config() -> Config {
        Config::from_partial(PartialConfig::default()).unwrap()
    }

    fn mock_tart_exec_ok() -> MockTartRunner {
        let mut tart = MockTartRunner::new();
        tart.expect_exec().returning(|_, _| {
            Ok(ExecOutput {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 0,
            })
        });
        tart
    }

    /// Create a temporary home directory with a pre-generated SSH key pair so that
    /// `ensure_tachikoma_key` skips `ssh-keygen` entirely. Returns the tempdir (must
    /// be kept alive for the duration of the test), the path to the private key, and
    /// the HOME lock guard (must also be kept alive).
    fn setup_temp_home() -> (
        tempfile::TempDir,
        std::path::PathBuf,
        std::sync::MutexGuard<'static, ()>,
    ) {
        let guard = HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempfile::tempdir().expect("tempdir");
        let ssh_dir = home.path().join(".ssh");
        std::fs::create_dir_all(&ssh_dir).unwrap();
        let key_path = ssh_dir.join("tachikoma");
        let pub_path = key_path.with_extension("pub");
        std::fs::write(
            &key_path,
            "-----BEGIN OPENSSH PRIVATE KEY-----\nfake\n-----END OPENSSH PRIVATE KEY-----\n",
        )
        .unwrap();
        std::fs::write(
            &pub_path,
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIfake tachikoma\n",
        )
        .unwrap();
        // Point HOME at the temp dir so dirs::home_dir() and tachikoma_key_path() resolve here.
        unsafe {
            std::env::set_var("HOME", home.path());
        }
        (home, key_path, guard)
    }

    #[tokio::test]
    async fn test_provision_sets_env() {
        let (_home, _key, _guard) = setup_temp_home();
        let ip = IpAddr::V4(Ipv4Addr::new(192, 168, 64, 10));
        let tart = mock_tart_exec_ok();

        let mut ssh = MockSshClient::new();
        ssh.expect_check_connection().returning(|_, _| Ok(true));

        let config = test_config();
        let result = provision_vm(
            &tart,
            &ssh,
            ip,
            "test-vm",
            "main",
            Path::new("/tmp/repo"),
            &config,
            &|_| {},
        )
        .await;
        assert!(result.is_ok(), "provision_vm failed: {result:?}");
    }

    #[tokio::test]
    async fn test_provision_handles_ssh_verify_failure() {
        let (_home, _key, _guard) = setup_temp_home();
        let ip = IpAddr::V4(Ipv4Addr::new(192, 168, 64, 10));
        let tart = mock_tart_exec_ok();

        let mut ssh = MockSshClient::new();
        // SSH verify fails but provisioning still succeeds
        ssh.expect_check_connection()
            .returning(|_, _| Err(crate::TachikomaError::Ssh("connection refused".into())));

        let config = test_config();
        let result = provision_vm(
            &tart,
            &ssh,
            ip,
            "test-vm",
            "main",
            Path::new("/tmp/repo"),
            &config,
            &|_| {},
        )
        .await;
        assert!(result.is_ok(), "provision_vm failed: {result:?}");
    }

    #[tokio::test]
    async fn test_inject_keychain_sets_api_key_env() {
        use std::sync::{Arc, Mutex};

        let commands: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(vec![]));
        let cmds = commands.clone();

        let mut tart = MockTartRunner::new();
        tart.expect_exec().returning(move |_, args| {
            if args.len() >= 3 {
                cmds.lock().unwrap().push(args[2].clone());
            }
            Ok(ExecOutput {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 0,
            })
        });

        let creds = CredentialSource::Keychain("sk-ant-test-key".into());
        inject_credentials(&tart, "test-vm", &creds).await.unwrap();

        let cmds = commands.lock().unwrap();
        // Credentials are now base64-encoded for shell safety
        assert!(
            cmds.iter().any(|c| c.contains("base64 -d >> ~/.profile")),
            "Expected base64 profile injection, got: {cmds:?}"
        );
        assert!(
            !cmds.iter().any(|c| c.contains(".credentials.json")),
            "Keychain API key should not be written to .credentials.json"
        );
    }

    #[tokio::test]
    async fn test_inject_file_writes_credentials_json() {
        use std::sync::{Arc, Mutex};

        let commands: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(vec![]));
        let cmds = commands.clone();

        let mut tart = MockTartRunner::new();
        tart.expect_exec().returning(move |_, args| {
            if args.len() >= 3 {
                cmds.lock().unwrap().push(args[2].clone());
            }
            Ok(ExecOutput {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 0,
            })
        });

        let creds = CredentialSource::File(r#"{"oauth":"token"}"#.into());
        inject_credentials(&tart, "test-vm", &creds).await.unwrap();

        let cmds = commands.lock().unwrap();
        assert!(
            cmds.iter().any(|c| c.contains(".credentials.json")),
            "File creds should write to .credentials.json, got: {cmds:?}"
        );
    }

    #[tokio::test]
    async fn test_inject_api_key_sets_env() {
        use std::sync::{Arc, Mutex};

        let commands: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(vec![]));
        let cmds = commands.clone();

        let mut tart = MockTartRunner::new();
        tart.expect_exec().returning(move |_, args| {
            if args.len() >= 3 {
                cmds.lock().unwrap().push(args[2].clone());
            }
            Ok(ExecOutput {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 0,
            })
        });

        let creds = CredentialSource::ApiKey("sk-test-123".into());
        inject_credentials(&tart, "test-vm", &creds).await.unwrap();

        let cmds = commands.lock().unwrap();
        assert!(
            cmds.iter().any(|c| c.contains("base64 -d >> ~/.profile")),
            "Expected base64 profile injection, got: {cmds:?}"
        );
    }

    #[tokio::test]
    async fn test_inject_oauth_token_sets_env() {
        use std::sync::{Arc, Mutex};

        let commands: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(vec![]));
        let cmds = commands.clone();

        let mut tart = MockTartRunner::new();
        tart.expect_exec().returning(move |_, args| {
            if args.len() >= 3 {
                cmds.lock().unwrap().push(args[2].clone());
            }
            Ok(ExecOutput {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 0,
            })
        });

        let creds = CredentialSource::EnvVar("oauth-token-123".into());
        inject_credentials(&tart, "test-vm", &creds).await.unwrap();

        let cmds = commands.lock().unwrap();
        assert!(
            cmds.iter().any(|c| c.contains("base64 -d >> ~/.profile")),
            "Expected base64 profile injection, got: {cmds:?}"
        );
    }

    #[test]
    fn test_is_valid_env_name() {
        assert!(is_valid_env_name("AWS_REGION"));
        assert!(is_valid_env_name("ANTHROPIC_API_KEY"));
        assert!(is_valid_env_name("A"));
        assert!(!is_valid_env_name(""));
        assert!(!is_valid_env_name("0START"));
        assert!(!is_valid_env_name("has space"));
        assert!(!is_valid_env_name("lower"));
        assert!(!is_valid_env_name("key=value"));
        assert!(!is_valid_env_name("key;rm -rf /"));
    }

    #[test]
    fn test_extract_mcp_env_vars_basic() {
        let settings = serde_json::json!({
            "mcpServers": {
                "linear": {
                    "command": "npx",
                    "args": ["-y", "@anthropic/mcp-linear"],
                    "env": {
                        "LINEAR_API_KEY": "lin_api_abc123",
                        "LINEAR_TEAM_ID": "TEAM-42"
                    }
                },
                "github": {
                    "command": "npx",
                    "args": ["-y", "@anthropic/mcp-github"],
                    "env": {
                        "GITHUB_TOKEN": "ghp_xxxx"
                    }
                }
            }
        });

        let vars: std::collections::HashMap<_, _> =
            extract_mcp_env_vars(&settings).into_iter().collect();
        assert_eq!(vars.len(), 3);
        assert_eq!(vars["LINEAR_API_KEY"], "lin_api_abc123");
        assert_eq!(vars["LINEAR_TEAM_ID"], "TEAM-42");
        assert_eq!(vars["GITHUB_TOKEN"], "ghp_xxxx");
    }

    #[test]
    fn test_extract_mcp_env_vars_empty_settings() {
        let vars = extract_mcp_env_vars(&serde_json::json!({}));
        assert!(vars.is_empty());
    }

    #[test]
    fn test_extract_mcp_env_vars_no_env_field() {
        let settings = serde_json::json!({
            "mcpServers": {
                "some-server": { "command": "npx", "args": ["server"] }
            }
        });
        assert!(extract_mcp_env_vars(&settings).is_empty());
    }

    #[test]
    fn test_extract_mcp_env_vars_non_string_values_skipped() {
        let settings = serde_json::json!({
            "mcpServers": {
                "srv": {
                    "env": {
                        "GOOD_KEY": "good_value",
                        "BAD_KEY": 12345,
                        "NULL_KEY": null
                    }
                }
            }
        });
        let vars = extract_mcp_env_vars(&settings);
        assert_eq!(vars.len(), 1);
        assert_eq!(vars[0], ("GOOD_KEY".to_string(), "good_value".to_string()));
    }

    #[test]
    fn test_extract_mcp_env_vars_last_server_wins_on_conflict() {
        // serde_json::Map preserves insertion order; iterating alpha then beta means
        // beta overwrites alpha for the same key in our BTreeMap accumulator.
        let settings = serde_json::json!({
            "mcpServers": {
                "alpha": { "env": { "SHARED_KEY": "from_alpha" } },
                "beta":  { "env": { "SHARED_KEY": "from_beta"  } }
            }
        });
        let vars = extract_mcp_env_vars(&settings);
        assert_eq!(vars.len(), 1);
        assert_eq!(vars[0].1, "from_beta");
    }

    #[test]
    fn test_is_valid_mcp_env_name() {
        // Accepts uppercase (same as is_valid_env_name)
        assert!(is_valid_mcp_env_name("AWS_REGION"));
        assert!(is_valid_mcp_env_name("GITHUB_TOKEN"));
        // Also accepts lowercase and mixed-case (MCP-specific)
        assert!(is_valid_mcp_env_name("apiKey"));
        assert!(is_valid_mcp_env_name("NpmToken"));
        assert!(is_valid_mcp_env_name("linear_api_key"));
        // Rejects digits at start, empty, spaces, and shell metacharacters
        assert!(!is_valid_mcp_env_name(""));
        assert!(!is_valid_mcp_env_name("0START"));
        assert!(!is_valid_mcp_env_name("has space"));
        assert!(!is_valid_mcp_env_name("key=value"));
        assert!(!is_valid_mcp_env_name("key;rm -rf /"));
    }

    #[test]
    fn test_extract_mcp_env_vars_accepts_lowercase_keys() {
        let settings = serde_json::json!({
            "mcpServers": {
                "srv": {
                    "env": {
                        "apiKey": "lower-case-key",
                        "NpmToken": "mixed-case"
                    }
                }
            }
        });
        let vars: std::collections::HashMap<_, _> =
            extract_mcp_env_vars(&settings).into_iter().collect();
        assert_eq!(vars["apiKey"], "lower-case-key");
        assert_eq!(vars["NpmToken"], "mixed-case");
    }

    #[test]
    fn test_sync_mcp_servers_false_strips_mcp_section() {
        use std::sync::{Arc, Mutex};

        let injected: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(vec![]));
        let cap = injected.clone();

        let mut tart = MockTartRunner::new();
        tart.expect_exec().returning(move |_, args| {
            if args.len() >= 3 {
                cap.lock().unwrap().push(args[2].clone());
            }
            Ok(ExecOutput {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 0,
            })
        });

        // Build a settings JSON with mcpServers, hooks, and a normal field.
        let settings = serde_json::json!({
            "hooks": { "preToolUse": [] },
            "theme": "dark",
            "mcpServers": {
                "linear": { "command": "npx", "env": { "LINEAR_KEY": "secret" } }
            }
        });
        let settings_str = serde_json::to_string(&settings).unwrap();
        let encoded_input = b64(&settings_str);

        // Write settings.json to a temp dir and point HOME there.
        // Hold HOME_LOCK to avoid racing with other tests that mutate HOME.
        let _guard = HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let claude_dir = tmp.path().join(".claude");
        std::fs::create_dir_all(&claude_dir).unwrap();
        std::fs::write(claude_dir.join("settings.json"), &settings_str).unwrap();
        unsafe {
            std::env::set_var("HOME", tmp.path());
        }

        let config = Config::from_partial(PartialConfig {
            sync_mcp_servers: Some(false),
            ..Default::default()
        })
        .unwrap();

        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(inject_host_claude_settings(&tart, "vm", &config));

        let cmds = injected.lock().unwrap();
        // Find the base64-encoded settings injection command
        let settings_cmd = cmds
            .iter()
            .find(|c| c.contains("settings.json"))
            .expect("settings.json not written");

        // Decode the injected settings and verify mcpServers was stripped
        let b64_part = settings_cmd
            .split_whitespace()
            .find(|p| p.len() > 20 && !p.contains('/') && !p.contains('~'))
            .expect("b64 token not found");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(b64_part)
            .unwrap();
        let decoded_json: serde_json::Value = serde_json::from_slice(&decoded).unwrap();

        assert!(
            decoded_json.get("mcpServers").is_none(),
            "mcpServers should be stripped when sync_mcp_servers = false"
        );
        assert!(
            decoded_json.get("hooks").is_none(),
            "hooks should always be stripped"
        );
        assert_eq!(
            decoded_json.get("theme").and_then(|v| v.as_str()),
            Some("dark"),
            "theme should be preserved"
        );
        // Also verify no MCP env vars were injected into ~/.profile
        assert!(
            !cmds.iter().any(|c| c.contains("LINEAR_KEY")),
            "MCP env vars should not be injected when sync_mcp_servers = false"
        );
        // Re-drop the _ prefix
        let _ = encoded_input;
    }

    #[test]
    fn test_credential_values_are_single_quoted() {
        use std::sync::{Arc, Mutex};

        let commands: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(vec![]));
        let cmds = commands.clone();

        let mut tart = MockTartRunner::new();
        tart.expect_exec().returning(move |_, args| {
            if args.len() >= 3 {
                cmds.lock().unwrap().push(args[2].clone());
            }
            Ok(ExecOutput {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 0,
            })
        });

        // A key with a single-quote in it — the trickiest case.
        let creds = CredentialSource::ApiKey("sk-test'with'quotes".into());
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(inject_credentials(&tart, "test-vm", &creds))
            .unwrap();

        let cmds = commands.lock().unwrap();
        // The decoded profile line must use single-quoted value with escaped single quote.
        let profile_cmd = cmds
            .iter()
            .find(|c| c.contains("base64 -d >> ~/.profile"))
            .expect("no profile injection command");
        let b64_part = profile_cmd
            .split_whitespace()
            .find(|p| p.len() > 4 && !p.contains('~') && !p.contains('/'))
            .expect("b64 token not found");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(b64_part)
            .unwrap();
        let line = String::from_utf8(decoded).unwrap();
        assert!(
            line.contains("ANTHROPIC_API_KEY='sk-test'\\''with'\\''quotes'"),
            "Expected properly escaped single-quoted value, got: {line}"
        );
    }

    #[test]
    fn test_b64_roundtrip() {
        let input = "export ANTHROPIC_API_KEY=sk-test'with\"special\nchars\n";
        let encoded = b64(input);
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .unwrap();
        assert_eq!(String::from_utf8(decoded).unwrap(), input);
    }

    /// Verify that mount_and_configure_git creates a VM-local symlink so git inside
    /// the VM can resolve the host-format path from the unchanged .git pointer file.
    /// The shared .git file must NOT be rewritten (which would corrupt the host — issue #24).
    /// Must also NOT export GIT_DIR or GIT_WORK_TREE globally (issue #18).
    #[tokio::test]
    async fn test_mount_and_configure_git_creates_worktree_symlink() {
        use std::sync::{Arc, Mutex};

        let commands: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(vec![]));
        let cmds = commands.clone();

        let mut tart = MockTartRunner::new();
        tart.expect_exec().returning(move |_, args| {
            let cmd = args.get(2).cloned().unwrap_or_default();
            cmds.lock().unwrap().push(cmd.clone());
            // Simulate: .git file contains a worktrees reference; directory exists.
            let stdout = if cmd.contains("cat /mnt/tachikoma/code/.git") {
                "worktree:myrepo-feature-x".to_string()
            } else {
                String::new()
            };
            Ok(ExecOutput {
                stdout,
                stderr: String::new(),
                exit_code: 0,
            })
        });

        mount_and_configure_git(&tart, "test-vm", "feature-x")
            .await
            .unwrap();

        let cmds = commands.lock().unwrap();

        // Must NOT rewrite the shared .git file (that would corrupt the host — issue #24).
        // The write form is `> /mnt/tachikoma/code/.git`; a `sed` read of the same path
        // is fine and expected (the symlink command reads the path to get the host gitdir).
        let wrote_git_file = cmds
            .iter()
            .any(|c| c.contains("> /mnt/tachikoma/code/.git"));
        assert!(
            !wrote_git_file,
            "must not rewrite /mnt/tachikoma/code/.git — that file is shared with the host"
        );

        // Must create a symlink inside the VM pointing to the VM-local dotgit worktree dir
        let symlink_cmd = cmds
            .iter()
            .find(|c| c.contains("ln -sfn") && c.contains("worktrees/myrepo-feature-x"))
            .expect("should create a symlink for the worktree dotgit directory");
        assert!(
            symlink_cmd.contains("/mnt/tachikoma/dotgit/worktrees/myrepo-feature-x"),
            "symlink target should be VM-local dotgit worktree dir, got: {symlink_cmd}"
        );

        // Must NOT export GIT_DIR or GIT_WORK_TREE globally in ~/.profile
        let has_git_dir_export = cmds.iter().any(|c| c.contains("export GIT_DIR="));
        assert!(
            !has_git_dir_export,
            "must not export GIT_DIR globally — breaks git clone for plugins"
        );
        let has_git_work_tree_export = cmds.iter().any(|c| c.contains("export GIT_WORK_TREE="));
        assert!(
            !has_git_work_tree_export,
            "must not export GIT_WORK_TREE globally — breaks git clone for plugins"
        );

        // Must still cd into code directory
        let has_cd = cmds.iter().any(|c| c.contains("cd /mnt/tachikoma/code"));
        assert!(has_cd, "should still cd into code directory in ~/.profile");
    }

    #[tokio::test]
    async fn test_install_claude_skips_when_already_present() {
        use std::sync::{Arc, Mutex};
        let cmds: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(vec![]));
        let cmds_clone = Arc::clone(&cmds);

        let mut tart = crate::tart::MockTartRunner::new();
        tart.expect_exec().returning(move |_, args| {
            let cmd = args.get(2).cloned().unwrap_or_default();
            cmds_clone.lock().unwrap().push(cmd.clone());
            // The probe command — return a non-empty stdout so install is skipped.
            if cmd.contains("command -v") {
                Ok(crate::tart::types::ExecOutput {
                    stdout: "/home/admin/.local/bin/claude\n".to_string(),
                    stderr: String::new(),
                    exit_code: 0,
                })
            } else {
                Ok(crate::tart::types::ExecOutput {
                    stdout: String::new(),
                    stderr: String::new(),
                    exit_code: 0,
                })
            }
        });

        install_claude(&tart, "test-vm").await.unwrap();

        let recorded = cmds.lock().unwrap().clone();
        // Should NOT have run the curl install
        assert!(
            !recorded
                .iter()
                .any(|c| c.contains("curl") && c.contains("claude.ai/install.sh")),
            "expected install to be skipped, recorded: {recorded:?}"
        );
    }

    #[tokio::test]
    async fn test_install_codex_skips_install_but_writes_config_when_present() {
        use std::sync::{Arc, Mutex};
        let cmds: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(vec![]));
        let cmds_clone = Arc::clone(&cmds);

        let mut tart = crate::tart::MockTartRunner::new();
        tart.expect_exec().returning(move |_, args| {
            let cmd = args.get(2).cloned().unwrap_or_default();
            cmds_clone.lock().unwrap().push(cmd.clone());
            if cmd.contains("command -v codex") {
                Ok(crate::tart::types::ExecOutput {
                    stdout: "/usr/local/bin/codex\n".to_string(),
                    stderr: String::new(),
                    exit_code: 0,
                })
            } else {
                Ok(crate::tart::types::ExecOutput {
                    stdout: String::new(),
                    stderr: String::new(),
                    exit_code: 0,
                })
            }
        });

        let config = crate::config::Config::from_partial(crate::config::PartialConfig {
            credential_proxy: Some(true),
            ..Default::default()
        })
        .unwrap();

        install_codex(&tart, "test-vm", &config).await.unwrap();

        let recorded = cmds.lock().unwrap().clone();
        // Should NOT have run the npm install
        assert!(
            !recorded
                .iter()
                .any(|c| c.contains("npm install -g @openai/codex")),
            "expected npm install to be skipped, recorded: {recorded:?}"
        );
        // SHOULD have written the config
        assert!(
            recorded.iter().any(|c| c.contains("~/.codex/config.toml")),
            "expected codex config write, recorded: {recorded:?}"
        );
    }
}
