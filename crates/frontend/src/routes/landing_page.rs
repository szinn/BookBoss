use dioxus::prelude::*;
use serde::{Deserialize, Serialize};

use crate::{
    Route,
    components::{LoginForm, RegisterAdminForm},
    password::{password_is_valid, password_requirements},
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct LandingState {
    pub is_authenticated: bool,
    pub has_users: bool,
}

/// The result of a login with a correct username and password.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum LoginOutcome {
    LoggedIn,
    /// No session is started until the user has replaced their temporary
    /// password through [`change_password_and_login`].
    MustChangePassword,
}

/// What the login page needs to show the SSO button.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct SsoConfig {
    pub label: String,
    /// Where the sign-in starts. Always at the base URL, because the provider
    /// returns there and the session cookie belongs to one host name.
    pub start_url: String,
}

/// The login a user has just proved, kept in memory while they choose a new
/// password.
#[derive(Clone, PartialEq)]
pub(crate) struct TemporaryCredentials {
    pub username: String,
    pub password: String,
}

// Written by hand so that the password can't end up in a log.
impl std::fmt::Debug for TemporaryCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TemporaryCredentials").field("username", &self.username).finish_non_exhaustive()
    }
}

#[cfg(feature = "server")]
use {
    crate::password::validate_password_strength,
    crate::routes::server_helpers::to_server_err,
    crate::server::OidcClientCell,
    crate::server::{AuthSession, end_sessions_after_password_change},
    bb_core::{CoreServices, auth::ForcedPasswordChange},
};

/// Doesn't say whether the username or the password was wrong.
const INVALID_LOGIN: &str = "Invalid username or password";

/// Returns the SSO button's label and address when SSO is enabled and
/// currently available, `None` otherwise. Attempts OIDC discovery on demand
/// via [`OidcClientCell::ensure_client`] if it hasn't succeeded yet, so a
/// recovered IdP is picked up on the next login-page load without
/// restarting the server.
#[get(
    "/api/v1/get_sso_config",
    oidc_cell: Option<axum::Extension<std::sync::Arc<OidcClientCell>>>,
)]
pub(crate) async fn get_sso_config() -> Result<Option<SsoConfig>, ServerFnError> {
    let Some(axum::Extension(cell)) = oidc_cell else {
        return Ok(None);
    };
    if cell.ensure_client().await.is_some() {
        Ok(Some(SsoConfig {
            label: cell.config().button_label().to_owned(),
            start_url: format!("{}/auth/oidc/start", cell.base_url().trim_end_matches('/')),
        }))
    } else {
        Ok(None)
    }
}

#[get("/api/v1/get_landing_state", core_services: axum::Extension<std::sync::Arc<CoreServices>>, auth_session: axum::Extension<AuthSession>)]
async fn get_landing_state() -> Result<LandingState, ServerFnError> {
    let is_authenticated = auth_session.current_user.as_ref().is_some_and(|u| !u.username.is_empty());

    let users = core_services.user_service.list_users(None, Some(1)).await.map_err(to_server_err)?;

    Ok(LandingState {
        is_authenticated,
        has_users: !users.is_empty(),
    })
}

/// Logs a user in, unless `change_password_on_login` is set: then the session
/// is **not** started yet.
#[put("/api/v1/login", core_services: axum::Extension<std::sync::Arc<CoreServices>>, auth_session: axum::Extension<AuthSession>)]
pub(crate) async fn perform_login(username: String, password: String) -> Result<LoginOutcome, ServerFnError> {
    match core_services.auth_service.is_valid_login(&username, &password).await.map_err(to_server_err)? {
        Some(user) if user.change_password_on_login => Ok(LoginOutcome::MustChangePassword),
        Some(user) => {
            auth_session.login_user(user.id);
            Ok(LoginOutcome::LoggedIn)
        }
        None => Err(ServerFnError::new(INVALID_LOGIN)),
    }
}

/// Replaces the temporary password of a user who has not yet been logged in,
/// then starts the session. The temporary password is the proof of identity.
/// Only succeeds when `change_password_on_login` is set.
#[post(
    "/api/v1/change_password_and_login",
    core_services: axum::Extension<std::sync::Arc<CoreServices>>,
    auth_session: axum::Extension<AuthSession>
)]
pub(crate) async fn change_password_and_login(username: String, current_password: String, new_password: String) -> Result<(), ServerFnError> {
    validate_password_strength(&new_password)?;

    match core_services
        .auth_service
        .complete_forced_password_change(&username, &current_password, &new_password)
        .await
        .map_err(to_server_err)?
    {
        ForcedPasswordChange::Changed { user, ended_session_ids } => {
            end_sessions_after_password_change(&auth_session, core_services.auth_service.as_ref(), user.id, &ended_session_ids, true).await;
            Ok(())
        }
        ForcedPasswordChange::Unchanged => Err(ServerFnError::new("New password must be different from your current password.")),
        ForcedPasswordChange::Rejected => Err(ServerFnError::new(INVALID_LOGIN)),
    }
}

#[put("/api/v1/register_admin", core_services: axum::Extension<std::sync::Arc<CoreServices>>, auth_session: axum::Extension<AuthSession>)]
pub(crate) async fn register_admin(username: String, full_name: String, password: String, email: String) -> Result<(), ServerFnError> {
    use std::collections::HashSet;

    use bb_core::{types::Capability, user::NewUser};

    // Server-side full name validation
    if full_name.trim().is_empty() {
        return Err(ServerFnError::new("Full name is required"));
    }

    validate_password_strength(&password)?;

    // Safety check: ensure no users exist yet
    let existing = core_services.user_service.list_users(None, Some(1)).await.map_err(to_server_err)?;

    if !existing.is_empty() {
        return Err(ServerFnError::new("An admin user already exists"));
    }

    let new_user = NewUser::new(username, password, email, HashSet::from([Capability::SuperAdmin]), full_name, false).map_err(to_server_err)?;

    let user = core_services.user_service.add_user(new_user).await.map_err(to_server_err)?;

    auth_session.login_user(user.id);

    Ok(())
}

#[component]
pub(crate) fn LandingPage(login_failed: Option<u8>) -> Element {
    let navigator = use_navigator();
    let landing_state = use_server_future(get_landing_state)?;
    let mut must_change: Signal<Option<TemporaryCredentials>> = use_signal(|| None);

    // Match `perform_login`'s error text exactly so SSO failures are
    // indistinguishable from bad passwords (no leak that SSO was attempted).
    // `is_some()` rather than `== Some(1)` so any value of the param triggers
    // the message — the OIDC callback always writes `1`, but defending against
    // future producers writing `true`/empty/etc. is essentially free.
    let initial_error: Option<String> = login_failed.is_some().then(|| INVALID_LOGIN.to_string());

    use_effect(move || {
        if let Some(Ok(ref state)) = landing_state()
            && state.is_authenticated
        {
            navigator.push(Route::BooksPage {});
        }
    });

    rsx! {
        document::Stylesheet { href: asset!("/assets/tailwind.css") }
        document::Link { rel: "icon", href: asset!("/assets/favicon.ico") }
        document::Link {
            rel: "apple-touch-icon",
            sizes: "180x180",
            href: asset!("/assets/apple-touch-icon.png"),
        }

        div { class: "min-h-screen bg-gray-100 dark:bg-slate-900 flex items-center justify-center p-4",
            if let Some(credentials) = must_change() {
                ForceChangePasswordForm {
                    credentials,
                    on_changed: move |()| {
                        navigator.push(Route::BooksPage {});
                        must_change.set(None);
                    },
                    on_cancel: move |()| must_change.set(None),
                }
            } else {
                match landing_state() {
                    None => rsx! {
                        div { class: "text-gray-500 dark:text-slate-400 text-sm", "Loading…" }
                    },
                    Some(Err(e)) => rsx! {
                        div { class: "bg-white dark:bg-slate-800 rounded-2xl shadow-lg p-8 max-w-md w-full text-red-600 text-sm",
                            "Unable to load page: {e}"
                        }
                    },
                    Some(Ok(LandingState { is_authenticated: true, .. })) => rsx! {
                        div { class: "text-gray-500 dark:text-slate-400 text-sm", "Redirecting…" }
                    },
                    Some(Ok(LandingState { has_users: false, .. })) => rsx! {
                        RegisterAdminForm {}
                    },
                    _ => rsx! {
                        LoginForm {
                            on_must_change: move |credentials| must_change.set(Some(credentials)),
                            initial_error: initial_error.clone(),
                        }
                    },
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// ForceChangePasswordForm
// ---------------------------------------------------------------------------

#[component]
fn ForceChangePasswordForm(credentials: TemporaryCredentials, on_changed: EventHandler<()>, on_cancel: EventHandler<()>) -> Element {
    let mut password = use_signal(String::new);
    let mut confirm_password = use_signal(String::new);
    let mut error_msg: Signal<Option<String>> = use_signal(|| None);
    let mut saving = use_signal(|| false);

    let pw_touched = use_memo(move || !password().is_empty());
    let requirements = use_memo(move || password_requirements(&password()));
    let confirm_touched = use_memo(move || !confirm_password().is_empty());
    let passwords_match = use_memo(move || password() == confirm_password());

    // autofocus doesn't fire on dynamically inserted elements, so focus
    // manually.
    use_effect(move || {
        spawn(async move {
            let _ = document::eval("document.getElementById('fcp-password')?.focus()").await;
        });
    });

    rsx! {
        div { class: "bg-white dark:bg-slate-800 rounded-2xl shadow-lg w-full max-w-md",
            div { class: "pt-8 pb-2",
                img {
                    src: asset!("/assets/BookBoss-Banner.png"),
                    alt: "BookBoss",
                    class: "w-full h-auto",
                }
            }
            form {
                class: "p-8",
                onsubmit: move |e| {
                    e.prevent_default();
                    let pw = password();
                    let cpw = confirm_password();

                    if !password_is_valid(&pw) {
                        error_msg.set(Some(
                            "Password does not meet all of the requirements listed above.".to_string(),
                        ));
                        return;
                    }
                    if pw != cpw {
                        error_msg.set(Some("Passwords do not match.".to_string()));
                        return;
                    }

                    error_msg.set(None);
                    saving.set(true);

                    let TemporaryCredentials { username, password: current_password } = credentials.clone();
                    spawn(async move {
                        match change_password_and_login(username, current_password, pw).await {
                            Ok(()) => on_changed.call(()),
                            Err(ServerFnError::ServerError { message, .. }) => {
                                error_msg.set(Some(message));
                                saving.set(false);
                            }
                            Err(e) => {
                                error_msg.set(Some(e.to_string()));
                                saving.set(false);
                            }
                        }
                    });
                },

                h2 { class: "text-2xl font-bold text-gray-800 dark:text-slate-100 mb-1 text-center", "Change Password" }
                p { class: "text-sm text-gray-500 dark:text-slate-400 text-center mb-6",
                    "Your account requires a new password before you can continue."
                }

                if let Some(msg) = error_msg() {
                    div { class: "mb-4 p-3 bg-red-50 border border-red-200 text-red-700 rounded-lg text-sm",
                        {msg}
                    }
                }

                div { class: "mb-4",
                    label { class: "block text-sm font-medium text-gray-700 dark:text-slate-300 mb-1",
                        r#for: "fcp-password",
                        "New Password"
                    }
                    input {
                        id: "fcp-password",
                        r#type: "password",
                        class: "w-full px-3 py-2 border border-gray-300 dark:border-slate-600 rounded-lg bg-white dark:bg-slate-700 text-gray-900 dark:text-slate-100 placeholder-gray-400 dark:placeholder-slate-400 focus:outline-hidden focus:ring-2 focus:ring-indigo-500 focus:border-indigo-500",
                        placeholder: "Choose a strong password",
                        value: password,
                        oninput: move |e| password.set(e.value()),
                        disabled: saving,
                        autofocus: true,
                    }
                    if pw_touched() {
                        div { class: "mt-2 space-y-1",
                            for (rule, satisfied) in requirements() {
                                div {
                                    class: if satisfied {
                                        "flex items-center gap-1.5 text-xs text-green-600"
                                    } else {
                                        "flex items-center gap-1.5 text-xs text-gray-400"
                                    },
                                    span { if satisfied { "✓" } else { "○" } }
                                    span { {rule} }
                                }
                            }
                        }
                    }
                }

                div { class: "mb-6",
                    label { class: "block text-sm font-medium text-gray-700 dark:text-slate-300 mb-1",
                        r#for: "fcp-confirm",
                        "Confirm Password"
                    }
                    input {
                        id: "fcp-confirm",
                        r#type: "password",
                        class: "w-full px-3 py-2 border border-gray-300 dark:border-slate-600 rounded-lg bg-white dark:bg-slate-700 text-gray-900 dark:text-slate-100 placeholder-gray-400 dark:placeholder-slate-400 focus:outline-hidden focus:ring-2 focus:ring-indigo-500 focus:border-indigo-500",
                        placeholder: "Re-enter your password",
                        value: confirm_password,
                        oninput: move |e| confirm_password.set(e.value()),
                        disabled: saving,
                    }
                    if confirm_touched() {
                        div {
                            class: if passwords_match() {
                                "mt-1 flex items-center gap-1.5 text-xs text-green-600"
                            } else {
                                "mt-1 flex items-center gap-1.5 text-xs text-red-500"
                            },
                            span { if passwords_match() { "✓" } else { "✗" } }
                            span {
                                if passwords_match() { "Passwords match" } else { "Passwords do not match" }
                            }
                        }
                    }
                }

                button {
                    class: "w-full py-2 px-4 bg-indigo-600 hover:bg-indigo-700 disabled:bg-indigo-400 text-white font-semibold rounded-lg transition-colors mb-3",
                    r#type: "submit",
                    disabled: saving(),
                    if saving() { "Saving…" } else { "Set New Password" }
                }

                button {
                    class: "w-full py-2 px-4 border border-gray-300 dark:border-slate-600 text-gray-700 dark:text-slate-300 font-medium rounded-lg hover:bg-gray-50 dark:hover:bg-slate-700 transition-colors",
                    r#type: "button",
                    disabled: saving(),
                    onclick: move |_| on_cancel.call(()),
                    "Cancel"
                }
            }
        }
    }
}

#[cfg(all(test, feature = "server"))]
mod tests {
    use axum::http::{Method, StatusCode};
    use bb_core::user::{User, UserToken};
    use dioxus::prelude::ServerFnError;
    use serde_json::json;

    use super::TemporaryCredentials;
    use crate::server::{
        fake_provider::FakeProvider,
        test_app::{ANONYMOUS, Browser, TestApp},
    };

    const TEMPORARY: &str = "Temp0rary-Pass!";
    const NEW: &str = "Brand-New-Pass1!";

    async fn log_in(browser: &mut Browser, app: &TestApp, username: &str, password: &str) -> (StatusCode, String) {
        let args = json!({ "username": username, "password": password });
        browser.call(app, Method::PUT, "/api/v1/login", &args).await
    }

    async fn change_password(browser: &mut Browser, app: &TestApp, username: &str, current: &str, new: &str) -> (StatusCode, String) {
        let args = json!({ "username": username, "current_password": current, "new_password": new });
        browser.call(app, Method::POST, "/api/v1/change_password_and_login", &args).await
    }

    /// The message the forms show for a failed call. Like the client, it reads
    /// the original error from `data`.
    fn error_message((status, body): (StatusCode, String)) -> String {
        assert!(!status.is_success(), "expected an error, got {body}");
        let mut body: serde_json::Value = serde_json::from_str(&body).unwrap();
        match serde_json::from_value(body["data"].take()).unwrap() {
            ServerFnError::ServerError { message, .. } => message,
            other => panic!("unexpected error: {other}"),
        }
    }

    /// Asserts that nobody is signed in and the user still has to change their
    /// temporary password.
    async fn assert_still_pending(browser: &mut Browser, app: &TestApp, user: &User) {
        assert_eq!(browser.whoami(app).await, ANONYMOUS);
        assert!(app.services.auth_service.delete_by_user_id(user.id).await.unwrap().is_empty());
        let user = app.find_user(user.id).await;
        assert!(user.change_password_on_login);
        assert!(user.check_password(TEMPORARY));
    }

    #[tokio::test]
    async fn login_with_a_temporary_password_starts_no_session_and_hides_the_token() {
        let app = TestApp::new().await;
        let alice = app.add_pending_user("alice", TEMPORARY).await;
        let mut browser = Browser::default();

        let (status, body) = log_in(&mut browser, &app, "alice", TEMPORARY).await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(!body.contains(&alice.token.to_string()), "{body}");
        assert_eq!(body, r#""MustChangePassword""#);
        assert_still_pending(&mut browser, &app, &alice).await;
    }

    #[tokio::test]
    async fn wrong_temporary_password_is_refused() {
        let app = TestApp::new().await;
        let alice = app.add_pending_user("alice", TEMPORARY).await;
        let mut browser = Browser::default();

        let response = change_password(&mut browser, &app, "alice", "Wrong-Passw0rd!", NEW).await;

        assert_eq!(error_message(response), "Invalid username or password");
        assert_still_pending(&mut browser, &app, &alice).await;
    }

    #[tokio::test]
    async fn token_is_not_accepted_as_username_or_password() {
        let app = TestApp::new().await;
        let alice = app.add_pending_user("alice", TEMPORARY).await;
        let token = UserToken::new(alice.id).to_string();
        let mut browser = Browser::default();

        for (username, current) in [(token.as_str(), TEMPORARY), ("alice", token.as_str()), (token.as_str(), token.as_str())] {
            let response = change_password(&mut browser, &app, username, current, NEW).await;
            assert_eq!(error_message(response), "Invalid username or password");
        }
        assert_still_pending(&mut browser, &app, &alice).await;
    }

    #[tokio::test]
    async fn unchanged_password_is_refused() {
        let app = TestApp::new().await;
        let alice = app.add_pending_user("alice", TEMPORARY).await;
        let mut browser = Browser::default();

        let response = change_password(&mut browser, &app, "alice", TEMPORARY, TEMPORARY).await;

        assert_eq!(error_message(response), "New password must be different from your current password.");
        assert_still_pending(&mut browser, &app, &alice).await;
    }

    #[tokio::test]
    async fn weak_new_password_is_refused_before_the_temporary_password_is_checked() {
        let app = TestApp::new().await;
        let alice = app.add_pending_user("alice", TEMPORARY).await;
        let mut browser = Browser::default();

        let response = change_password(&mut browser, &app, "alice", "Wrong-Passw0rd!", "short").await;

        assert_eq!(error_message(response), "Password must be at least 12 characters");
        assert_still_pending(&mut browser, &app, &alice).await;
    }

    #[tokio::test]
    async fn right_temporary_password_changes_the_password_and_signs_in() {
        let app = TestApp::new().await;
        let alice = app.add_pending_user("alice", TEMPORARY).await;
        let mut browser = Browser::default();

        let (status, body) = change_password(&mut browser, &app, "alice", TEMPORARY, NEW).await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(browser.whoami(&app).await, "alice");
        let alice = app.find_user(alice.id).await;
        assert!(!alice.change_password_on_login);
        assert!(alice.check_password(NEW));

        // The new password now logs in directly.
        let mut other = Browser::default();
        let (status, body) = log_in(&mut other, &app, "alice", NEW).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, r#""LoggedIn""#);
        assert_eq!(other.whoami(&app).await, "alice");
    }

    #[tokio::test]
    async fn sso_button_links_to_the_base_url() {
        let provider = FakeProvider::healthy("").await;

        for base_url in ["https://books.example.com", "https://books.example.com/"] {
            let app = TestApp::with_sso(&provider, base_url).await;

            let body = Browser::default().get(&app, "/api/v1/get_sso_config").await;

            let config: serde_json::Value = serde_json::from_str(&body).unwrap();
            let expected = json!({ "label": "Sign in with SSO", "start_url": "https://books.example.com/auth/oidc/start" });
            assert_eq!(config, expected, "{base_url}");
        }
    }

    #[test]
    fn debug_output_hides_the_temporary_password() {
        let credentials = TemporaryCredentials {
            username: "alice".to_owned(),
            password: TEMPORARY.to_owned(),
        };

        let debug = format!("{credentials:?}");

        assert!(debug.contains("alice"), "{debug}");
        assert!(!debug.contains(TEMPORARY), "{debug}");
    }
}
