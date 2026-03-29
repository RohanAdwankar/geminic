use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use clap::Parser;
use headless_chrome::{Browser, LaunchOptionsBuilder, protocol::cdp::Runtime::RemoteObject};
use serde_json::Value;
use tempfile::TempDir;

const GEMINI_URL: &str = "https://gemini.google.com/app";
const POLL_INTERVAL: Duration = Duration::from_millis(1_000);
const DEFAULT_TIMEOUT_SECS: u64 = 90;

#[derive(Debug, Parser)]
#[command(author, version, about = "Ask Gemini Web from the terminal")]
struct Cli {
    /// The prompt to send to Gemini.
    #[arg(required = true)]
    prompt: Vec<String>,

    /// Chrome profile directory name inside the user data dir, e.g. Default or Profile 1.
    #[arg(long, default_value = "Default")]
    profile: String,

    /// Chrome user data directory. Defaults to the standard Chrome path for the current OS.
    #[arg(long)]
    user_data_dir: Option<PathBuf>,

    /// Path to the Chrome executable.
    #[arg(long)]
    chrome_path: Option<PathBuf>,

    /// Show a visible Chrome window instead of running in the background.
    #[arg(long)]
    show_browser: bool,

    /// Keep the browser open after printing the response.
    #[arg(long)]
    keep_open: bool,

    /// Maximum time to wait for the response.
    #[arg(long, default_value_t = DEFAULT_TIMEOUT_SECS)]
    timeout_secs: u64,
}

fn main() {
    if let Err(err) = run() {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let prompt = cli.prompt.join(" ");
    let user_data_dir = match cli.user_data_dir {
        Some(path) => path,
        None => default_chrome_user_data_dir()
            .context("could not determine the default Chrome user data directory")?,
    };
    let chrome_path = cli.chrome_path.or_else(find_chrome_path);
    let profile_dir = user_data_dir.join(&cli.profile);

    if !profile_dir.exists() {
        bail!(
            "Chrome profile directory not found: {}",
            profile_dir.display()
        );
    }

    let automation_profile = clone_profile_for_automation(&user_data_dir, &cli.profile)?;
    let profile_arg = format!("--profile-directory={}", cli.profile);
    let launch_options = LaunchOptionsBuilder::default()
        .headless(!cli.show_browser)
        .idle_browser_timeout(Duration::from_secs(cli.timeout_secs + 30))
        .path(chrome_path)
        .user_data_dir(Some(automation_profile.path().to_path_buf()))
        .args(vec![OsStr::new(profile_arg.as_str())])
        .build()
        .map_err(|err| anyhow!("failed to build Chrome launch options: {err}"))?;

    let browser = Browser::new(launch_options).context("failed to start Chrome")?;
    let tab = browser.new_tab().context("failed to create Chrome tab")?;

    tab.navigate_to(GEMINI_URL)
        .context("failed to open Gemini")?;
    tab.wait_until_navigated()
        .context("Gemini page did not finish loading")?;

    wait_for_ready(&tab, Duration::from_secs(30))?;
    submit_prompt(&tab, &prompt)?;

    wait_for_response(&tab, Duration::from_secs(cli.timeout_secs))?;

    if !cli.keep_open {
        println!();
    }

    if cli.keep_open {
        loop {
            thread::sleep(Duration::from_secs(60));
        }
    }

    Ok(())
}

fn wait_for_ready(tab: &headless_chrome::Tab, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let state = eval_json(
            tab,
            r#"
(() => {
  const editable = document.querySelector('textarea, div[contenteditable="true"], rich-textarea div[contenteditable="true"]');
  const loginHint = Array.from(document.querySelectorAll('a, button, div'))
    .some((el) => /sign in/i.test(el.textContent || ''));
  return {
    ready: Boolean(editable),
    loginHint,
    title: document.title,
  };
})()
"#,
        )?;

        let ready = state.get("ready").and_then(Value::as_bool).unwrap_or(false);
        let login_hint = state
            .get("loginHint")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if ready {
            return Ok(());
        }

        if login_hint {
            bail!(
                "Gemini appears to require sign-in in this Chrome profile. Log in once in Chrome and rerun."
            );
        }

        thread::sleep(POLL_INTERVAL);
    }

    bail!("timed out waiting for the Gemini prompt box to appear")
}

fn submit_prompt(tab: &headless_chrome::Tab, prompt: &str) -> Result<()> {
    let input = tab
        .wait_for_element("textarea, div[contenteditable=\"true\"], rich-textarea div[contenteditable=\"true\"]")
        .context("failed to find Gemini prompt input")?;

    input.focus().context("failed to focus Gemini prompt")?;
    input.click().context("failed to click Gemini prompt")?;

    input
        .call_js_fn(
            r#"
function() {
  if ("value" in this) {
    this.value = "";
    this.dispatchEvent(new Event("input", { bubbles: true }));
    this.dispatchEvent(new Event("change", { bubbles: true }));
  } else {
    this.textContent = "";
    this.dispatchEvent(new InputEvent("input", {
      bubbles: true,
      inputType: "deleteContentBackward",
      data: null,
    }));
  }
  return true;
}
"#,
            vec![],
            false,
        )
        .context("failed to clear Gemini prompt")?;

    tab.type_str(prompt)
        .context("failed to type prompt into Gemini")?;
    thread::sleep(Duration::from_millis(300));
    tab.press_key("Enter")
        .context("failed to press Enter in Gemini")?;

    Ok(())
}

fn wait_for_response(tab: &headless_chrome::Tab, timeout: Duration) -> Result<()> {
    use std::io::{self, Write};

    let deadline = Instant::now() + timeout;
    let mut last_text = String::new();
    let mut saw_output = false;

    while Instant::now() < deadline {
        let state = eval_json(
            tab,
            r#"
(() => {
  const responseCandidates = Array.from(document.querySelectorAll('message-content, .markdown, .model-response-text, [data-message-author-role="model"]'));
  const texts = responseCandidates
    .map((node) => (node.innerText || node.textContent || '').trim())
    .filter(Boolean);
  const stopButtonVisible = Array.from(document.querySelectorAll('button'))
    .some((button) => /stop generating/i.test(button.textContent || '') || /stop response/i.test(button.getAttribute('aria-label') || ''));
  return {
    latest: texts.length ? texts[texts.length - 1] : '',
    count: texts.length,
    stopButtonVisible,
  };
})()
"#,
        )?;

        let latest = state
            .get("latest")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let stop_visible = state
            .get("stopButtonVisible")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if !latest.is_empty() {
            if latest != last_text {
                let suffix = latest.strip_prefix(&last_text).unwrap_or(&latest);
                if !suffix.is_empty() {
                    print!("{suffix}");
                    io::stdout().flush().context("failed to flush stdout")?;
                    saw_output = true;
                }
            }

            if latest == last_text && !stop_visible {
                return Ok(());
            }
            last_text = latest;
        }

        thread::sleep(POLL_INTERVAL);
    }

    if saw_output {
        return Ok(());
    }

    bail!("timed out waiting for a Gemini response")
}

fn eval_json(tab: &headless_chrome::Tab, script: &str) -> Result<Value> {
    let wrapped = format!("JSON.stringify({script})");
    let result = tab
        .evaluate(&wrapped, false)
        .with_context(|| format!("JavaScript evaluation failed: {script}"))?;
    let raw = decode_string(result)?;
    serde_json::from_str(&raw).with_context(|| format!("failed to parse JSON from page: {raw}"))
}

fn decode_string(result: RemoteObject) -> Result<String> {
    result
        .value
        .and_then(|value| value.as_str().map(str::to_owned))
        .context("JavaScript did not return a string value")
}

fn default_chrome_user_data_dir() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let home = dirs::home_dir()?;
        return Some(home.join("Library/Application Support/Google/Chrome"));
    }

    #[cfg(target_os = "linux")]
    {
        let home = dirs::home_dir()?;
        return Some(home.join(".config/google-chrome"));
    }

    #[cfg(target_os = "windows")]
    {
        let local = dirs::data_local_dir()?;
        return Some(local.join("Google/Chrome/User Data"));
    }

    #[allow(unreachable_code)]
    None
}

fn find_chrome_path() -> Option<PathBuf> {
    let candidates = [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
        "/usr/bin/google-chrome",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
    ];

    candidates
        .iter()
        .map(Path::new)
        .find(|path| path.exists())
        .map(Path::to_path_buf)
}

fn clone_profile_for_automation(user_data_dir: &Path, profile: &str) -> Result<TempDir> {
    let temp_dir = TempDir::new().context("failed to create temporary Chrome profile")?;
    let target_profile_dir = temp_dir.path().join(profile);
    copy_dir_recursive(&user_data_dir.join(profile), &target_profile_dir)?;

    for name in ["Local State", "First Run"] {
        let source = user_data_dir.join(name);
        if source.exists() {
            fs::copy(&source, temp_dir.path().join(name))
                .with_context(|| format!("failed to copy {}", source.display()))?;
        }
    }

    Ok(temp_dir)
}

fn copy_dir_recursive(source: &Path, destination: &Path) -> Result<()> {
    fs::create_dir_all(destination)
        .with_context(|| format!("failed to create {}", destination.display()))?;

    for entry in
        fs::read_dir(source).with_context(|| format!("failed to read {}", source.display()))?
    {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let target = destination.join(entry.file_name());

        if file_type.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else if file_type.is_file() {
            fs::copy(entry.path(), &target)
                .with_context(|| format!("failed to copy {}", entry.path().display()))?;
        }
    }

    Ok(())
}
