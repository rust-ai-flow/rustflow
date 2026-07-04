use clap::Args;
use crossterm::style::Stylize;
use rustflow_tools::security::SecurityPolicy;

/// Check system dependencies and configuration.
#[derive(Args, Debug)]
pub struct DoctorArgs {
    /// Also run optional checks (Ollama, API keys, running server).
    #[arg(long)]
    pub full: bool,

    /// Run read-only security posture checks without printing secret values.
    #[arg(long)]
    pub security: bool,
}

// ── Check result ──────────────────────────────────────────────────────────────

#[derive(Debug, PartialEq)]
enum Status {
    Ok,
    Warn,
    Fail,
}

struct Check {
    label: String,
    status: Status,
    detail: String,
    hint: Option<String>,
}

impl Check {
    fn ok(label: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            status: Status::Ok,
            detail: detail.into(),
            hint: None,
        }
    }

    fn warn(label: impl Into<String>, detail: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            status: Status::Warn,
            detail: detail.into(),
            hint: Some(hint.into()),
        }
    }

    fn fail(label: impl Into<String>, detail: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            status: Status::Fail,
            detail: detail.into(),
            hint: Some(hint.into()),
        }
    }
}

// ── Probe helpers ─────────────────────────────────────────────────────────────

fn cmd_version(cmd: &str, args: &[&str]) -> Option<String> {
    std::process::Command::new(cmd)
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.lines().next().unwrap_or("").trim().to_string())
}

async fn http_get(url: &str, timeout_ms: u64) -> Result<String, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(timeout_ms))
        .build()
        .map_err(|e| e.to_string())?;

    client
        .get(url)
        .send()
        .await
        .map_err(|e| e.to_string())?
        .text()
        .await
        .map_err(|e| e.to_string())
}

// ── Checks ────────────────────────────────────────────────────────────────────

fn check_rustc() -> Check {
    match cmd_version("rustc", &["--version"]) {
        Some(v) => Check::ok("Rust toolchain", v),
        None => Check::fail(
            "Rust toolchain",
            "not found",
            "Install via https://rustup.rs",
        ),
    }
}

fn check_cargo() -> Check {
    match cmd_version("cargo", &["--version"]) {
        Some(v) => Check::ok("Cargo", v),
        None => Check::fail("Cargo", "not found", "Install via https://rustup.rs"),
    }
}

fn check_rustflow() -> Check {
    match cmd_version("rustflow", &["--version"]) {
        Some(v) => Check::ok("rustflow binary", v),
        None => Check::warn("rustflow binary", "not found in PATH", "Run: ./install.sh"),
    }
}

fn check_env_key(name: &str, provider: &str, url: &str) -> Check {
    check_env_key_value(name, provider, url, std::env::var(name).ok().as_deref())
}

fn check_env_key_value(name: &str, provider: &str, url: &str, value: Option<&str>) -> Check {
    let label = format!("{name} env var");
    match value {
        Some(val) if !val.is_empty() => Check::ok(label, "set"),
        _ => Check::warn(
            label,
            "not set",
            format!("Required for {provider}; get a key at {url}"),
        ),
    }
}

async fn check_ollama() -> Check {
    match http_get("http://localhost:11434/api/version", 2000).await {
        Ok(body) => {
            let version = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v["version"].as_str().map(String::from))
                .unwrap_or_else(|| "running".to_string());
            Check::ok("Ollama", format!("v{version} at localhost:11434"))
        }
        Err(_) => Check::warn(
            "Ollama",
            "not reachable on localhost:11434",
            "Install from https://ollama.com — needed for local models",
        ),
    }
}

async fn check_server() -> Check {
    match http_get("http://localhost:18790/health", 1000).await {
        Ok(body) => {
            let version = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v["version"].as_str().map(String::from))
                .unwrap_or_else(|| "ok".to_string());
            Check::ok(
                "RustFlow server",
                format!("running v{version} at localhost:18790"),
            )
        }
        Err(_) => Check::warn(
            "RustFlow server",
            "not running",
            "Start with: rustflow serve",
        ),
    }
}

fn check_dotenv() -> Check {
    let path = std::path::Path::new(".env");
    if path.exists() {
        Check::ok(".env file", "found in current directory")
    } else {
        Check::warn(
            ".env file",
            "not found in current directory",
            "Copy .env.example to .env and fill in your API keys",
        )
    }
}

fn check_run_store_dir() -> Check {
    match std::env::var_os("RUSTFLOW_RUN_STORE_DIR") {
        Some(path) if !path.is_empty() => Check::ok(
            "Run store directory",
            format!("custom: {}", std::path::PathBuf::from(path).display()),
        ),
        _ => Check::ok("Run store directory", "default: ./.rustflow/runs"),
    }
}

fn check_default_shell_policy() -> Check {
    let policy = SecurityPolicy::default();
    if !policy.shell.enabled && !policy.shell.allow_shell_mode {
        Check::ok("Shell execution", "disabled by default")
    } else {
        Check::warn(
            "Shell execution",
            "default policy is permissive",
            "Review SecurityPolicy::default() before running untrusted workflows",
        )
    }
}

fn check_default_env_policy() -> Check {
    let policy = SecurityPolicy::default();
    if !policy.env.allow_all && policy.env.is_sensitive("OPENAI_API_KEY") {
        Check::ok(
            "Environment access",
            "bulk reads disabled; sensitive keys redacted",
        )
    } else {
        Check::warn(
            "Environment access",
            "default policy may expose environment values",
            "Review EnvPolicy defaults before running untrusted workflows",
        )
    }
}

// ── Render ────────────────────────────────────────────────────────────────────

fn print_check(c: &Check) {
    let (icon, label) = match c.status {
        Status::Ok => (
            format!("{}", "✓".green().bold()),
            c.label.clone().green().to_string(),
        ),
        Status::Warn => (
            format!("{}", "!".yellow().bold()),
            c.label.clone().yellow().to_string(),
        ),
        Status::Fail => (
            format!("{}", "✗".red().bold()),
            c.label.clone().red().to_string(),
        ),
    };
    println!("  [{icon}] {label:<28}  {}", c.detail.as_str().dark_grey());
    if let Some(hint) = &c.hint {
        println!("       {}  {hint}", " ".repeat(28).dark_grey());
    }
}

// ── Entry point ───────────────────────────────────────────────────────────────

pub async fn execute(args: DoctorArgs) -> anyhow::Result<()> {
    println!();
    println!("  {}  RustFlow Doctor", "⚕".bold());
    println!();

    let mut checks: Vec<Check> = if args.security {
        Vec::new()
    } else {
        vec![
            check_rustc(),
            check_cargo(),
            check_rustflow(),
            check_dotenv(),
        ]
    };

    if args.security {
        println!("  {}  Running security checks...\n", "·".dark_grey());

        checks.push(check_env_key(
            "OPENAI_API_KEY",
            "OpenAI",
            "https://platform.openai.com/api-keys",
        ));
        checks.push(check_env_key(
            "ANTHROPIC_API_KEY",
            "Anthropic",
            "https://console.anthropic.com",
        ));
        checks.push(check_dotenv());
        checks.push(check_run_store_dir());
        checks.push(check_default_shell_policy());
        checks.push(check_default_env_policy());
    }

    if args.full {
        println!("  {}  Running full checks...\n", "·".dark_grey());

        if !args.security {
            // LLM provider env vars
            checks.push(check_env_key(
                "OPENAI_API_KEY",
                "OpenAI",
                "https://platform.openai.com/api-keys",
            ));
            checks.push(check_env_key(
                "ANTHROPIC_API_KEY",
                "Anthropic",
                "https://console.anthropic.com",
            ));
        }

        // Network checks
        checks.push(check_ollama().await);
        checks.push(check_server().await);
    }

    let fails = checks.iter().filter(|c| c.status == Status::Fail).count();
    let warns = checks.iter().filter(|c| c.status == Status::Warn).count();

    for c in &checks {
        print_check(c);
    }

    println!();

    if fails == 0 && warns == 0 {
        println!("  {}  All checks passed.", "✓".green().bold());
    } else {
        if fails > 0 {
            println!("  {}  {} check(s) failed.", "✗".red().bold(), fails);
        }
        if warns > 0 {
            println!(
                "  {}  {} check(s) need attention.",
                "!".yellow().bold(),
                warns
            );
        }
        if !args.full && !args.security {
            println!();
            println!(
                "  {}  Run `rustflow doctor --full` for provider/server checks, or `rustflow doctor --security` for security checks.",
                "·".dark_grey()
            );
        }
    }

    println!();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_key_check_never_prints_secret_prefix() {
        let check = check_env_key_value(
            "OPENAI_API_KEY",
            "OpenAI",
            "https://platform.openai.com/api-keys",
            Some("sk-test-secret-value"),
        );

        assert_eq!(check.status, Status::Ok);
        assert_eq!(check.detail, "set");
        assert!(!check.detail.contains("sk-test"));
        assert!(!check.detail.contains("secret"));
    }

    #[test]
    fn env_key_check_reports_missing_without_secret_hint() {
        let check = check_env_key_value(
            "ANTHROPIC_API_KEY",
            "Anthropic",
            "https://console.anthropic.com",
            None,
        );

        assert_eq!(check.status, Status::Warn);
        assert_eq!(check.detail, "not set");
    }
}
