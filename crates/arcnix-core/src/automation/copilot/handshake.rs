//! The handshake with the runtime: what Arcnix asks for, and what it requires before any session.
//!
//! An explicit feature list replaces the stdio defaults, so Arcnix requests every token whose
//! behavior it uses. `config/capabilities/list` must then report every required method,
//! notification and server feature, and echo every requested token except the optional ones. A
//! missing one stops the copilot with a message naming it (design: Handshake; M0 criterion 1).
use std::time::Duration;
use std::{error, fmt};

use serde_json::{Value, json};

use super::connection::{CallError, Connection};
use super::runtime::{KEY_VAR, PROFILE, Route};

/// The tokens Arcnix requests in `client_hello`.
pub const FEATURES: [&str; 9] = [
    "approval.typed.v1",
    "session.work_mode.v1",
    "state.session_hydrate.v1",
    "projection.envelope.v2",
    "user_question.v1",
    "turn.steer_active_only.v1",
    "auxiliary.rest_to_ws.v1",
    "context.lifecycle.v1",
    "event.turn_steer_dropped.v1",
];

/// Requested tokens the copilot works without: without `context.lifecycle.v1` the panel never
/// shows the summary notice.
pub const OPTIONAL_FEATURES: [&str; 1] = ["context.lifecycle.v1"];

pub const REQUIRED_METHODS: [&str; 11] = [
    "session/open",
    "session/hydrate",
    "session/tool_list/set",
    "session/tool_list/get",
    "turn/start",
    "turn/interrupt",
    "turn/steer",
    "approval/respond",
    "user_question/respond",
    "peer/tools/register",
    "peer/tool/result",
];

pub const REQUIRED_NOTIFICATIONS: [&str; 5] = [
    "projection/envelope",
    "approval/requested",
    "user_question/requested",
    "peer/tool/call",
    "peer/tool/cancel",
];

/// The server-reported feature that host-scoped mode is in force.
pub const REQUIRED_FEATURE: &str = "runtime.host_scoped_profile.v1";

/// The parameters of `client_hello`.
pub fn client_hello(version: &str) -> Value {
    json!({
        "transport": "stdio",
        "client": {"name": "arcnix", "version": version},
        "supported_features": FEATURES,
    })
}

/// What the runtime offers beyond the requirements.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Capabilities {
    /// `session/delete`. Delete conversation stays disabled by decision 7 either way; without it,
    /// Test connection also says its test conversation is kept.
    pub session_delete: bool,
    pub title_set: bool,
    /// `profile/llm/list`: confirms the persisted route before a session opens.
    pub llm_list: bool,
    /// `profile/sub_providers/list`: confirms there are none.
    pub sub_providers_list: bool,
    /// `context.lifecycle.v1` was echoed: the panel can show the summary notice.
    pub lifecycle_notice: bool,
}

/// A requirement the runtime does not meet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Missing {
    /// The answer has no capability lists at all.
    NoCapabilities,
    Method(&'static str),
    Notification(&'static str),
    /// A required server feature, or a requested token that was not echoed.
    Feature(&'static str),
}
impl fmt::Display for Missing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoCapabilities => f.write_str("the runtime did not report its capabilities"),
            Self::Method(name) => write!(f, "the runtime lacks the method {name}"),
            Self::Notification(name) => write!(f, "the runtime lacks the notification {name}"),
            Self::Feature(name) => write!(f, "the runtime lacks the feature {name}"),
        }
    }
}

/// Checks the result of `config/capabilities/list`.
pub fn check_capabilities(result: &Value) -> Result<Capabilities, Vec<Missing>> {
    let Some(capabilities) = result.get("capabilities").filter(|value| value.is_object()) else {
        return Err(vec![Missing::NoCapabilities]);
    };
    let listed = |field: &str, name: &str| {
        capabilities
            .get(field)
            .and_then(Value::as_array)
            .is_some_and(|items| items.iter().any(|item| item.as_str() == Some(name)))
    };
    let method = |name: &str| listed("supported_methods", name);
    let feature = |name: &str| listed("supported_features", name);
    let mut missing: Vec<Missing> = REQUIRED_METHODS
        .into_iter()
        .filter(|name| !method(name))
        .map(Missing::Method)
        .collect();
    missing.extend(
        REQUIRED_NOTIFICATIONS
            .into_iter()
            .filter(|name| !listed("supported_notifications", name))
            .map(Missing::Notification),
    );
    missing.extend(
        std::iter::once(REQUIRED_FEATURE)
            .chain(
                FEATURES
                    .into_iter()
                    .filter(|name| !OPTIONAL_FEATURES.contains(name)),
            )
            .filter(|name| !feature(name))
            .map(Missing::Feature),
    );
    if !missing.is_empty() {
        return Err(missing);
    }
    Ok(Capabilities {
        session_delete: method("session/delete"),
        title_set: method("session/title.set"),
        llm_list: method("profile/llm/list"),
        sub_providers_list: method("profile/sub_providers/list"),
        lifecycle_notice: feature("context.lifecycle.v1"),
    })
}

/// Checks `profile/llm/list`: exactly the configured primary route, and no fallbacks. This confirms
/// what is persisted, not what the running process loaded (design: Profile lifecycle, step 9).
pub fn check_llm_list(result: &Value, route: &Route) -> Result<(), String> {
    let primary = &result["primary"];
    let wire = &primary["route"];
    let text = |value: &Value| value.as_str().map(str::to_owned);
    let shown = (
        text(&primary["family_id"]),
        text(&primary["model_id"]),
        text(&wire["base_url"]),
        text(&wire["api_key_env"]),
    );
    let expected = (
        Some(route.family.clone()),
        Some(route.model.clone()),
        route.base_url.clone(),
        route.keyed.then(|| KEY_VAR.to_owned()),
    );
    if shown != expected {
        return Err(format!(
            "the runtime's profile names another route: {shown:?}"
        ));
    }
    if result.get("fallbacks") != Some(&json!([])) {
        return Err("the runtime's profile has fallback routes".into());
    }
    Ok(())
}

/// Checks `profile/sub_providers/list`: an empty list.
pub fn check_sub_providers(result: &Value) -> Result<(), String> {
    match result.get("sub_providers").and_then(Value::as_array) {
        Some(items) if items.is_empty() => Ok(()),
        Some(_) => Err("the runtime's profile has sub-providers".into()),
        None => Err("the runtime did not list its sub-providers".into()),
    }
}

/// Why the handshake failed. Each is a configuration failure, never retried automatically.
#[derive(Debug)]
pub enum HandshakeError {
    Call(&'static str, CallError),
    Missing(Vec<Missing>),
    Profile(String),
}
impl fmt::Display for HandshakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Call(method, error) => {
                write!(f, "The copilot cannot start: {method} failed: {error}.")
            }
            Self::Missing(missing) => {
                let names: Vec<String> = missing.iter().map(ToString::to_string).collect();
                write!(f, "The copilot cannot start: {}.", names.join(", "))
            }
            Self::Profile(problem) => write!(f, "The copilot cannot start: {problem}."),
        }
    }
}
impl error::Error for HandshakeError {}

/// `client_hello`, the capability check, then the profile checks where the runtime offers them.
pub fn handshake(
    connection: &Connection,
    version: &str,
    route: &Route,
    timeout: Duration,
) -> Result<Capabilities, HandshakeError> {
    let call = |method: &'static str, params: Value| {
        connection
            .call(method, params, timeout)
            .map_err(|error| HandshakeError::Call(method, error))
    };
    call("client_hello", client_hello(version))?;
    let capabilities = check_capabilities(&call("config/capabilities/list", json!({}))?)
        .map_err(HandshakeError::Missing)?;
    if capabilities.llm_list {
        check_llm_list(
            &call("profile/llm/list", json!({"profile_id": PROFILE}))?,
            route,
        )
        .map_err(HandshakeError::Profile)?;
    }
    if capabilities.sub_providers_list {
        check_sub_providers(&call(
            "profile/sub_providers/list",
            json!({"profile_id": PROFILE}),
        )?)
        .map_err(HandshakeError::Profile)?;
    }
    Ok(capabilities)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full() -> Value {
        let mut methods: Vec<&str> = REQUIRED_METHODS.to_vec();
        methods.extend([
            "session/delete",
            "session/title.set",
            "profile/llm/list",
            "profile/sub_providers/list",
        ]);
        let mut features: Vec<&str> = FEATURES.to_vec();
        features.push(REQUIRED_FEATURE);
        json!({"capabilities": {
            "supported_methods": methods,
            "supported_notifications": REQUIRED_NOTIFICATIONS,
            "supported_features": features,
        }})
    }
    fn without(field: &str, name: &str) -> Value {
        without_in(full(), field, name)
    }
    fn without_in(mut value: Value, field: &str, name: &str) -> Value {
        let items = value["capabilities"][field].as_array_mut().unwrap();
        items.retain(|item| item.as_str() != Some(name));
        value
    }

    #[test]
    fn hello_requests_every_token_explicitly() {
        let hello = client_hello("0.7.2");
        assert_eq!(hello["supported_features"], json!(FEATURES));
        assert_eq!(hello["transport"], "stdio");
    }

    #[test]
    fn a_complete_runtime_passes_and_reports_its_options() {
        let all = Capabilities {
            session_delete: true,
            title_set: true,
            llm_list: true,
            sub_providers_list: true,
            lifecycle_notice: true,
        };
        assert_eq!(check_capabilities(&full()), Ok(all));
        let bare = without("supported_methods", "session/delete");
        let bare = without_in(bare, "supported_features", "context.lifecycle.v1");
        let expected = Capabilities {
            session_delete: false,
            lifecycle_notice: false,
            ..all
        };
        assert_eq!(check_capabilities(&bare), Ok(expected));
    }

    #[test]
    fn each_missing_requirement_is_named() {
        for name in REQUIRED_METHODS {
            assert_eq!(
                check_capabilities(&without("supported_methods", name)),
                Err(vec![Missing::Method(name)])
            );
        }
        for name in REQUIRED_NOTIFICATIONS {
            let missing = Missing::Notification(name);
            assert_eq!(
                check_capabilities(&without("supported_notifications", name)),
                Err(vec![missing])
            );
        }
        for name in FEATURES
            .into_iter()
            .filter(|name| !OPTIONAL_FEATURES.contains(name))
            .chain([REQUIRED_FEATURE])
        {
            assert_eq!(
                check_capabilities(&without("supported_features", name)),
                Err(vec![Missing::Feature(name)])
            );
        }
        assert_eq!(
            check_capabilities(&json!({})),
            Err(vec![Missing::NoCapabilities])
        );
        assert_eq!(
            check_capabilities(&json!({"capabilities": []})),
            Err(vec![Missing::NoCapabilities])
        );
        let empty = check_capabilities(&json!({"capabilities": {}})).unwrap_err();
        assert_eq!(
            empty.len(),
            REQUIRED_METHODS.len() + REQUIRED_NOTIFICATIONS.len() + FEATURES.len()
        );
        assert_eq!(
            Missing::Method("turn/steer").to_string(),
            "the runtime lacks the method turn/steer"
        );
    }

    fn route() -> Route {
        Route {
            family: "custom".into(),
            model: "mock-model".into(),
            base_url: Some("http://127.0.0.1:9/v1".into()),
            api_type: Some("openai".into()),
            keyed: true,
        }
    }

    #[test]
    fn the_profile_checks_want_exactly_the_configured_route() {
        let shown = json!({
            "primary": {"family_id": "custom", "model_id": "mock-model",
                "route": {"base_url": "http://127.0.0.1:9/v1", "api_key_env": KEY_VAR}},
            "fallbacks": [],
        });
        assert_eq!(check_llm_list(&shown, &route()), Ok(()));
        let changed = |pointer: &str, value: Value| {
            let mut changed = shown.clone();
            *changed.pointer_mut(pointer).unwrap() = value;
            check_llm_list(&changed, &route())
        };
        assert!(changed("/primary/family_id", json!("openai")).is_err());
        assert!(changed("/primary/model_id", json!("other")).is_err());
        assert!(changed("/primary/route/base_url", json!("http://decoy/v1")).is_err());
        assert!(changed("/primary/route/api_key_env", json!("OPENAI_API_KEY")).is_err());
        assert!(changed("/fallbacks", json!([{"family_id": "openai"}])).is_err());
        assert!(check_llm_list(&json!({"primary": shown["primary"]}), &route()).is_err());
        let keyless = Route {
            keyed: false,
            ..route()
        };
        assert!(check_llm_list(&shown, &keyless).is_err());
        assert_eq!(check_sub_providers(&json!({"sub_providers": []})), Ok(()));
        assert!(check_sub_providers(&json!({"sub_providers": [{"id": "x"}]})).is_err());
        assert!(check_sub_providers(&json!({})).is_err());
    }
}
