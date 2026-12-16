//! Checks on a session's tool list, made before any turn.
//!
//! Arcnix sets each session's kernel tool list with `session/tool_list/set`, then reads it back
//! with `session/tool_list/get`. Both answers must describe exactly that session, the `_main`
//! profile and that list. The `set` answer must name an integer version that applies from the next
//! turn, and a status, if it has one, must be `"set"`; the `get` answer must say `status: "set"`
//! with the same version. A
//! probe session's list is empty. When a conversation is reopened, the version saved with it is the
//! one expected. Any problem blocks the conversation, and a later send in it stays blocked (design:
//! Probe sessions, Registration lifecycle; M0 criterion 5, C5.4 and C5.8).
use std::fmt;

use serde_json::Value;

/// The profile every copilot session runs under.
pub const PROFILE: &str = "_main";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Problem {
    NotAnObject,
    OtherSession,
    /// The answer names no profile, or another one.
    Profile(Option<String>),
    OtherTools,
    NoVersion,
    VersionNotAnInteger,
    NotNextTurn,
    Status(Option<String>),
    NoExpectedVersion,
    VersionMismatch {
        expected: i64,
        answered: i64,
    },
}
impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAnObject => f.write_str("the answer is not an object"),
            Self::OtherSession => f.write_str("it names another session"),
            Self::Profile(Some(profile)) => {
                write!(f, "it names profile {profile:?}, not {PROFILE}")
            }
            Self::Profile(None) => f.write_str("it names no profile"),
            Self::OtherTools => f.write_str("it names other tools"),
            Self::NoVersion => f.write_str("it has no version"),
            Self::VersionNotAnInteger => f.write_str("its version is not an integer"),
            Self::NotNextTurn => f.write_str("it does not apply from the next turn"),
            Self::Status(Some(status)) => write!(f, "its status is {status:?}"),
            Self::Status(None) => f.write_str("it has no status"),
            Self::NoExpectedVersion => f.write_str("no version is known to compare with"),
            Self::VersionMismatch { expected, answered } => {
                write!(f, "it names version {answered}, not {expected}")
            }
        }
    }
}

/// The problems with a `session/tool_list/set` answer for `session_id` and `tools`.
pub fn set_answer_problems(answer: &Value, session_id: &str, tools: &[&str]) -> Vec<Problem> {
    let Some(object) = answer.as_object() else {
        return vec![Problem::NotAnObject];
    };
    let mut problems = Vec::new();
    if object.get("session_id").and_then(Value::as_str) != Some(session_id) {
        problems.push(Problem::OtherSession);
    }
    problems.extend(profile_problem(object));
    if !names_exactly(object.get("generic_tools"), tools) {
        problems.push(Problem::OtherTools);
    }
    if let Err(problem) = version(object.get("version")) {
        problems.push(problem);
    }
    if object.get("applies").and_then(Value::as_str) != Some("next_turn") {
        problems.push(Problem::NotNextTurn);
    }
    if let Some(status) = object.get("status")
        && status.as_str() != Some("set")
    {
        problems.push(Problem::Status(status.as_str().map(str::to_owned)));
    }
    problems
}

/// The problems with a `session/tool_list/get` answer, compared with the version `set` answered at
/// open, or the version saved with the conversation at reopen.
pub fn get_answer_problems(
    answer: &Value,
    session_id: &str,
    tools: &[&str],
    expected_version: Option<i64>,
) -> Vec<Problem> {
    let Some(object) = answer.as_object() else {
        return vec![Problem::NotAnObject];
    };
    let mut problems = Vec::new();
    match object.get("status").and_then(Value::as_str) {
        Some("set") => {}
        status => problems.push(Problem::Status(status.map(str::to_owned))),
    }
    if object.get("session_id").and_then(Value::as_str) != Some(session_id) {
        problems.push(Problem::OtherSession);
    }
    problems.extend(profile_problem(object));
    if !names_exactly(object.get("generic_tools"), tools) {
        problems.push(Problem::OtherTools);
    }
    match (version(object.get("version")), expected_version) {
        (Err(problem), _) => problems.push(problem),
        (Ok(_), None) => problems.push(Problem::NoExpectedVersion),
        (Ok(answered), Some(expected)) if answered != expected => {
            problems.push(Problem::VersionMismatch { expected, answered })
        }
        (Ok(_), Some(_)) => {}
    }
    problems
}

/// Checks both answers at open. On success, the version to save with the conversation.
pub fn check_open(
    set: &Value,
    get: &Value,
    session_id: &str,
    tools: &[&str],
) -> Result<i64, Vec<Problem>> {
    let mut problems = set_answer_problems(set, session_id, tools);
    let expected = version(set.get("version")).ok();
    problems.extend(
        get_answer_problems(get, session_id, tools, expected)
            .into_iter()
            .filter(|problem| {
                // The set answer's own version problem is already reported.
                expected.is_some() || *problem != Problem::NoExpectedVersion
            }),
    );
    match expected {
        Some(version) if problems.is_empty() => Ok(version),
        _ => Err(problems),
    }
}

/// Checks the `get` answer at reopen against the version saved with the conversation.
pub fn check_reopen(
    get: &Value,
    session_id: &str,
    tools: &[&str],
    saved_version: Option<i64>,
) -> Result<(), Vec<Problem>> {
    let problems = get_answer_problems(get, session_id, tools, saved_version);
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

/// Both answers carry `profile_id` at the pinned runtime (`rpc_peers.rs`, L2224–L2231 and
/// L2262–L2270); it must be `_main`.
fn profile_problem(object: &serde_json::Map<String, Value>) -> Option<Problem> {
    match object.get("profile_id") {
        Some(Value::String(profile)) if profile == PROFILE => None,
        Some(Value::String(profile)) => Some(Problem::Profile(Some(profile.clone()))),
        _ => Some(Problem::Profile(None)),
    }
}

fn version(value: Option<&Value>) -> Result<i64, Problem> {
    match value {
        None | Some(Value::Null) => Err(Problem::NoVersion),
        Some(Value::Number(number)) => number.as_i64().ok_or(Problem::VersionNotAnInteger),
        Some(_) => Err(Problem::VersionNotAnInteger),
    }
}

fn names_exactly(value: Option<&Value>, tools: &[&str]) -> bool {
    value.and_then(Value::as_array).is_some_and(|listed| {
        listed.len() == tools.len()
            && listed
                .iter()
                .zip(tools)
                .all(|(listed, tool)| listed.as_str() == Some(tool))
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const SESSION: &str = "_main:api:0b7d";
    const TOOLS: &[&str] = &["ask_user_question"];

    fn set_answer() -> Value {
        json!({"session_id": SESSION, "profile_id": "_main", "generic_tools": TOOLS, "version": 3,
            "applies": "next_turn"})
    }
    fn get_answer() -> Value {
        json!({"session_id": SESSION, "profile_id": "_main", "status": "set", "generic_tools": TOOLS,
            "version": 3})
    }
    fn with(mut value: Value, key: &str, field: Option<Value>) -> Value {
        match field {
            Some(field) => value[key] = field,
            None => drop(value.as_object_mut().unwrap().remove(key)),
        }
        value
    }

    #[test]
    fn a_matching_pair_opens_and_saves_its_version() {
        assert_eq!(
            check_open(&set_answer(), &get_answer(), SESSION, TOOLS),
            Ok(3)
        );
        assert_eq!(check_reopen(&get_answer(), SESSION, TOOLS, Some(3)), Ok(()));
    }

    #[test]
    fn a_probe_session_has_no_tools() {
        let set = with(set_answer(), "generic_tools", Some(json!([])));
        let get = with(get_answer(), "generic_tools", Some(json!([])));
        assert_eq!(check_open(&set, &get, SESSION, &[]), Ok(3));
        assert_eq!(
            check_open(&set_answer(), &get_answer(), SESSION, &[]),
            Err(vec![Problem::OtherTools; 2])
        );
    }

    /// C5.4's variants at open and at reopen: each one blocks the conversation.
    #[test]
    fn every_mismatch_in_the_get_answer_blocks() {
        let cases = [
            (
                "status absent",
                with(get_answer(), "status", None),
                Problem::Status(None),
            ),
            (
                "status unset",
                with(get_answer(), "status", Some(json!("unset"))),
                Problem::Status(Some("unset".into())),
            ),
            (
                "session mismatch",
                with(get_answer(), "session_id", Some(json!("other"))),
                Problem::OtherSession,
            ),
            (
                "version mismatch",
                with(get_answer(), "version", Some(json!(4))),
                Problem::VersionMismatch {
                    expected: 3,
                    answered: 4,
                },
            ),
            (
                "tools mismatch",
                with(get_answer(), "generic_tools", Some(json!(["shell"]))),
                Problem::OtherTools,
            ),
            (
                "tools absent",
                with(get_answer(), "generic_tools", None),
                Problem::OtherTools,
            ),
            (
                "get version absent",
                with(get_answer(), "version", None),
                Problem::NoVersion,
            ),
            (
                "get version null",
                with(get_answer(), "version", Some(Value::Null)),
                Problem::NoVersion,
            ),
        ];
        for (name, get, problem) in cases {
            assert_eq!(
                check_open(&set_answer(), &get, SESSION, TOOLS),
                Err(vec![problem.clone()]),
                "open: {name}"
            );
            assert_eq!(
                check_reopen(&get, SESSION, TOOLS, Some(3)),
                Err(vec![problem]),
                "reopen: {name}"
            );
        }
    }

    #[test]
    fn a_version_missing_anywhere_blocks() {
        let set = with(set_answer(), "version", None);
        assert_eq!(
            check_open(&set, &get_answer(), SESSION, TOOLS),
            Err(vec![Problem::NoVersion])
        );
        assert_eq!(
            check_reopen(&get_answer(), SESSION, TOOLS, None),
            Err(vec![Problem::NoExpectedVersion])
        );
        assert_eq!(
            check_reopen(&get_answer(), SESSION, TOOLS, Some(2)),
            Err(vec![Problem::VersionMismatch {
                expected: 2,
                answered: 3
            }])
        );
    }

    /// C5.8: the set answer is checked too, not only the get answer.
    #[test]
    fn every_mismatch_in_the_set_answer_blocks() {
        let cases = [
            (
                "another session",
                with(set_answer(), "session_id", Some(json!("other"))),
                Problem::OtherSession,
            ),
            (
                "another profile",
                with(set_answer(), "profile_id", Some(json!("work"))),
                Problem::Profile(Some("work".into())),
            ),
            (
                "other tools",
                with(set_answer(), "generic_tools", Some(json!([]))),
                Problem::OtherTools,
            ),
            (
                "boolean version",
                with(set_answer(), "version", Some(json!(true))),
                Problem::VersionNotAnInteger,
            ),
            (
                "fractional version",
                with(set_answer(), "version", Some(json!(3.5))),
                Problem::VersionNotAnInteger,
            ),
            (
                "text version",
                with(set_answer(), "version", Some(json!("3"))),
                Problem::VersionNotAnInteger,
            ),
            (
                "later turns",
                with(set_answer(), "applies", Some(json!("now"))),
                Problem::NotNextTurn,
            ),
            (
                "no applies",
                with(set_answer(), "applies", None),
                Problem::NotNextTurn,
            ),
            (
                "a status",
                with(set_answer(), "status", Some(json!("unset"))),
                Problem::Status(Some("unset".into())),
            ),
        ];
        for (name, set, problem) in cases {
            assert!(
                set_answer_problems(&set, SESSION, TOOLS).contains(&problem),
                "{name}"
            );
            assert!(
                check_open(&set, &get_answer(), SESSION, TOOLS).is_err(),
                "{name}"
            );
        }
        assert_eq!(
            set_answer_problems(&json!([1]), SESSION, TOOLS),
            vec![Problem::NotAnObject]
        );
        let with_status = with(set_answer(), "status", Some(json!("set")));
        assert_eq!(set_answer_problems(&with_status, SESSION, TOOLS), vec![]);
    }

    /// Slice 1 review, finding 2: both answers must name `_main`, at open and at reopen; the set
    /// answer's status stays optional.
    #[test]
    fn both_answers_must_name_the_main_profile() {
        let variants = [
            (None, Problem::Profile(None)),
            (Some(json!(null)), Problem::Profile(None)),
            (Some(json!(7)), Problem::Profile(None)),
            (Some(json!("work")), Problem::Profile(Some("work".into()))),
        ];
        for (profile, problem) in variants {
            let set = with(set_answer(), "profile_id", profile.clone());
            let get = with(get_answer(), "profile_id", profile.clone());
            assert_eq!(
                check_open(&set, &get_answer(), SESSION, TOOLS),
                Err(vec![problem.clone()]),
                "set {profile:?}"
            );
            assert_eq!(
                check_open(&set_answer(), &get, SESSION, TOOLS),
                Err(vec![problem.clone()]),
                "get {profile:?}"
            );
            assert_eq!(
                check_reopen(&get, SESSION, TOOLS, Some(3)),
                Err(vec![problem]),
                "reopen {profile:?}"
            );
        }
        let without_status = with(set_answer(), "status", None);
        assert_eq!(
            check_open(&without_status, &get_answer(), SESSION, TOOLS),
            Ok(3)
        );
    }

    #[test]
    fn tool_lists_must_match_in_order() {
        let tools = ["a", "b"];
        assert!(names_exactly(Some(&json!(["a", "b"])), &tools));
        assert!(!names_exactly(Some(&json!(["b", "a"])), &tools));
        assert!(!names_exactly(Some(&json!(["a"])), &tools));
        assert!(!names_exactly(Some(&json!(["a", "b", "c"])), &tools));
        assert!(!names_exactly(Some(&json!("a")), &tools));
    }
}
