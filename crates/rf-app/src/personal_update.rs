//! In-app "Push Update" panel for Rashid's personal 6-PC deployment via GitHub Releases & GitHub Actions.
//!
//! Only the admin PC stores a fine-grained GitHub Personal Access Token locally in
//! `%APPDATA%\rustyfiles\personal-release-token.txt` (never in `settings.toml` and never embedded in the binary).
//! All 6 PCs auto-update publicly from `https://github.com/RASHIDUDDIN/rustyfiles-personal/releases`.

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use gpui::*;
use rf_ui::input::InputState;
use rf_ui::{FluentBuilder as _, Icon, IconName as L, h_flex, tokens::icon, v_flex};

use crate::theme::Palette;

pub const PERSONAL_REPO_URL: &str = "https://github.com/RASHIDUDDIN/rustyfiles-personal";
pub const PERSONAL_ACTIONS_URL: &str = "https://github.com/RASHIDUDDIN/rustyfiles-personal/actions";
pub const DISPATCH_URL: &str = "https://api.github.com/repos/RASHIDUDDIN/rustyfiles-personal/actions/workflows/personal-release.yml/dispatches";
pub const DEFAULT_REF: &str = "personal-rashid";
const TOKEN_FILE: &str = "personal-release-token.txt";

#[derive(Clone, Debug, PartialEq, Eq)]
enum PushState {
    Idle,
    Pushing(String),
    Ok(String),
    Err(String),
}

static STATE: Mutex<PushState> = Mutex::new(PushState::Idle);

struct Fields {
    version: Entity<InputState>,
    notes: Entity<InputState>,
    token: Entity<InputState>,
    saved_token: bool,
}
impl Global for Fields {}

fn token_path() -> Option<PathBuf> {
    crate::settings::app_dir().map(|d| d.join(TOKEN_FILE))
}

fn load_token() -> String {
    token_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn save_token(token: &str) -> std::io::Result<()> {
    let Some(path) = token_path() else {
        return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "App config directory not found"));
    };
    let trimmed = token.trim();
    if trimmed.is_empty() {
        if path.exists() {
            std::fs::remove_file(path)?;
        }
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, trimmed)
}

/// Accepts clean `X.Y.Z` versions (optional leading `v`) so all PCs receive stable Velopack auto-updates. Pure.
pub fn validate_version(raw: &str) -> Result<String, &'static str> {
    let t = raw.trim();
    let v = t.strip_prefix('v').or_else(|| t.strip_prefix('V')).unwrap_or(t);
    let mut parts = v.split('.');
    let (Some(a), Some(b), Some(c), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return Err("Use X.Y.Z format (for example 1.3.7).");
    };
    if [a, b, c].iter().any(|p| p.is_empty() || !p.bytes().all(|ch| ch.is_ascii_digit())) {
        return Err("Version must contain digits only in X.Y.Z format.");
    }
    Ok(format!("{a}.{b}.{c}"))
}

/// Builds the GitHub workflow_dispatch JSON body. Pure.
pub fn dispatch_payload(version: &str, notes: &str, git_ref: &str) -> serde_json::Value {
    serde_json::json!({
        "ref": git_ref,
        "inputs": {
            "version": version,
            "notes": notes.trim(),
        }
    })
}

/// Calls GitHub's workflow_dispatch API off the UI thread.
fn dispatch_release(version: String, notes: String, token: String) -> Result<String, String> {
    let body = dispatch_payload(&version, &notes, DEFAULT_REF).to_string();
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15)))
        .http_status_as_error(false)
        .tls_config(ureq::tls::TlsConfig::builder().root_certs(ureq::tls::RootCerts::PlatformVerifier).build())
        .build()
        .into();
    let resp = agent
        .post(DISPATCH_URL)
        .header("Authorization", format!("Bearer {}", token.trim()))
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .header("User-Agent", "rustyfiles-personal-updater")
        .header("Content-Type", "application/json")
        .send(body.as_str())
        .map_err(|e| format!("Could not reach GitHub: {e}"))?;
    let status = resp.status().as_u16();
    if status == 204 {
        return Ok(format!("Triggered v{version} on GitHub Actions. All 6 PCs will auto-update once the build publishes."));
    }
    let detail = resp.into_body().read_to_string().unwrap_or_default();
    let msg = match status {
        401 => "Invalid GitHub token (401). Check your token.".to_string(),
        403 => "Token lacks permission (403). Grant Actions: Read and write on rustyfiles-personal.".to_string(),
        404 => "Workflow not found (404). Make sure RASHIDUDDIN/rustyfiles-personal has .github/workflows/personal-release.yml on branch personal-rashid.".to_string(),
        422 => format!("GitHub rejected the request (422): {}", detail.trim()),
        _ => format!("GitHub returned HTTP {status}: {}", detail.trim()),
    };
    Err(msg)
}

fn ensure_fields(window: &mut Window, cx: &mut App) -> (Entity<InputState>, Entity<InputState>, Entity<InputState>, bool) {
    if !cx.has_global::<Fields>() {
        let version = cx.new(|cx| InputState::new(window, cx).placeholder("1.3.7"));
        let notes = cx.new(|cx| InputState::new(window, cx).placeholder("Short update note (optional)"));
        let saved = load_token();
        let saved_token = !saved.is_empty();
        let token = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("GitHub token (admin PC only)").masked(true);
            if saved_token {
                s.set_value(saved, window, cx);
            }
            s
        });
        cx.set_global(Fields { version, notes, token, saved_token });
    }
    let f = cx.global::<Fields>();
    (f.version.clone(), f.notes.clone(), f.token.clone(), f.saved_token)
}

fn set_state(next: PushState) {
    *STATE.lock().unwrap_or_else(|p| p.into_inner()) = next;
}

fn current_state() -> PushState {
    STATE.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

pub(crate) fn card(p: &Palette, window: &mut Window, cx: &mut App) -> AnyElement {
    let (version_in, notes_in, token_in, saved_token) = ensure_fields(window, cx);
    let state = current_state();
    let pushing = matches!(state, PushState::Pushing(_));
    let status_el = match &state {
        PushState::Idle => None,
        PushState::Pushing(m) => Some((p.text_secondary, m.clone())),
        PushState::Ok(m) => Some((p.accent, m.clone())),
        PushState::Err(m) => Some((rgb(0xe05252).into(), m.clone())),
    };
    let field_box = |input: &Entity<InputState>| {
        div()
            .w_full()
            .px_2p5()
            .py_1()
            .rounded(crate::theme::RADIUS_SM)
            .border_1()
            .border_color(p.border)
            .bg(p.card_bg)
            .child(crate::text_menu::input(input).appearance(false))
    };

    v_flex()
        .w_full()
        .p_4()
        .gap_3()
        .rounded(crate::theme::RADIUS)
        .border_1()
        .border_color(p.border)
        .bg(p.card_bg)
        .child(
            h_flex()
                .w_full()
                .gap_3()
                .items_center()
                .child(Icon::new(L::Upload).size(icon::MD).text_color(p.accent))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(div().text_sm().font_weight(FontWeight::MEDIUM).text_color(p.text).child("Push personal update (6 PCs)"))
                        .child(div().text_xs().text_color(p.text_secondary).child("Triggers GitHub Actions on RASHIDUDDIN/rustyfiles-personal to build and publish a release. Only this admin PC needs a token.")),
                )
                .child(crate::settings_view::button("pu-open-actions", p, "Open Actions", |_, _| crate::settings_view::open_url(PERSONAL_ACTIONS_URL))),
        )
        .child(
            h_flex()
                .w_full()
                .gap_2()
                .items_center()
                .child(div().w(px(140.)).text_xs().text_color(p.text_secondary).child("Version (X.Y.Z)"))
                .child(div().flex_1().child(field_box(&version_in))),
        )
        .child(
            h_flex()
                .w_full()
                .gap_2()
                .items_center()
                .child(div().w(px(140.)).text_xs().text_color(p.text_secondary).child("Release notes"))
                .child(div().flex_1().child(field_box(&notes_in))),
        )
        .child(
            h_flex()
                .w_full()
                .gap_2()
                .items_center()
                .child(div().w(px(140.)).text_xs().text_color(p.text_secondary).child(if saved_token { "GitHub token (saved)" } else { "GitHub token" }))
                .child(div().flex_1().child(field_box(&token_in)))
                .child(crate::settings_view::button("pu-save-tok", p, "Save token", {
                    let token_in = token_in.clone();
                    move |window, cx| {
                        let val = token_in.read(cx).value().to_string();
                        match save_token(&val) {
                            Ok(()) => {
                                let has = !val.trim().is_empty();
                                cx.global_mut::<Fields>().saved_token = has;
                                set_state(PushState::Ok(if has { "GitHub token saved locally (not in settings.toml).".into() } else { "GitHub token cleared.".into() }));
                            }
                            Err(e) => set_state(PushState::Err(format!("Could not save token: {e}"))),
                        }
                        window.refresh();
                    }
                })),
        )
        .child(
            h_flex()
                .w_full()
                .gap_2()
                .items_center()
                .child(crate::settings_view::button("pu-push", p, if pushing { "Pushing…" } else { "Push Update" }, {
                    let version_in = version_in.clone();
                    let notes_in = notes_in.clone();
                    let token_in = token_in.clone();
                    move |window, cx| {
                        if matches!(current_state(), PushState::Pushing(_)) {
                            return;
                        }
                        let raw_ver = version_in.read(cx).value().to_string();
                        let version = match validate_version(&raw_ver) {
                            Ok(v) => v,
                            Err(e) => {
                                set_state(PushState::Err(e.into()));
                                window.refresh();
                                return;
                            }
                        };
                        let notes = notes_in.read(cx).value().to_string();
                        let typed_tok = token_in.read(cx).value().trim().to_string();
                        let token = if !typed_tok.is_empty() { typed_tok } else { load_token() };
                        if token.is_empty() {
                            set_state(PushState::Err("Enter and save a GitHub token with Actions: Read and write permission first.".into()));
                            window.refresh();
                            return;
                        }
                        let _ = save_token(&token);
                        cx.global_mut::<Fields>().saved_token = true;
                        set_state(PushState::Pushing(format!("Sending v{version} request to GitHub…")));
                        window.refresh();
                        let handle = window.window_handle();
                        cx.spawn(async move |cx| {
                            let res = cx.background_executor().spawn(async move { dispatch_release(version, notes, token) }).await;
                            match res {
                                Ok(ok) => set_state(PushState::Ok(ok)),
                                Err(err) => set_state(PushState::Err(err)),
                            }
                            let _ = handle.update(cx, |_, window, _| window.refresh());
                        })
                        .detach();
                    }
                }))
                .child(crate::settings_view::button("pu-open-repo", p, "Open Repo", |_, _| crate::settings_view::open_url(PERSONAL_REPO_URL)))
                .when_some(status_el, |d, (color, text)| {
                    d.child(div().flex_1().min_w_0().text_xs().text_color(color).child(text))
                }),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::{dispatch_payload, validate_version};

    #[test]
    fn accepts_clean_semver_and_rejects_invalid_or_prerelease_tags() {
        assert_eq!(validate_version("1.3.7"), Ok("1.3.7".into()));
        assert_eq!(validate_version(" v2.0.10 "), Ok("2.0.10".into()));
        assert!(validate_version("").is_err());
        assert!(validate_version("1.3").is_err());
        assert!(validate_version("1.3.7-beta.1").is_err());
        assert!(validate_version("1.a.7").is_err());
    }

    #[test]
    fn builds_expected_workflow_dispatch_payload() {
        let p = dispatch_payload("1.3.8", "  Added shortcut  ", "personal-rashid");
        assert_eq!(p["ref"], "personal-rashid");
        assert_eq!(p["inputs"]["version"], "1.3.8");
        assert_eq!(p["inputs"]["notes"], "Added shortcut");
    }
}
