use super::*;

#[test]
fn test_drop_env() {
    let mut args = vec![
        "FOO=bar".to_string(),
        "BAZ=qux".to_string(),
        "actual".to_string(),
        "command".to_string(),
    ];
    drop_env(&mut args);
    assert_eq!(args, vec!["actual", "command"]);
}

#[test]
fn test_drop_env_no_env_vars() {
    let mut args = vec!["actual".to_string(), "command".to_string()];
    let original = args.clone();
    drop_env(&mut args);
    assert_eq!(args, original);
}

#[test]
fn test_drop_env_empty() {
    let mut args = vec![];
    drop_env(&mut args);
    assert!(args.is_empty());
}

#[test]
fn test_drop_env_only_env_vars() {
    let mut args = vec!["FOO=bar".to_string(), "BAZ=qux".to_string()];
    drop_env(&mut args);
    assert!(args.is_empty());
}

#[test]
fn test_drop_env_with_equals_in_arg() {
    let mut args = vec![
        "FOO=bar".to_string(),
        "command".to_string(),
        "--option=value".to_string(),
    ];
    drop_env(&mut args);
    assert_eq!(args, vec!["command", "--option=value"]);
}

#[test]
fn test_template_context() {
    let context = template_context(
        &serde_json::json!({"fixed": 2, "value": "codemod"}),
        Some(&serde_json::json!({"codebase": "hello", "value": "extra"})),
    );
    assert_eq!(
        serde_json::Value::Object(context),
        serde_json::json!({"codebase": "hello", "fixed": 2, "value": "codemod"})
    );
    let context = template_context(
        &serde_json::Value::Null,
        Some(&serde_json::json!({"codebase": "hello"})),
    );
    assert_eq!(
        serde_json::Value::Object(context),
        serde_json::json!({"codebase": "hello"})
    );
    assert!(template_context(&serde_json::Value::Null, None).is_empty());
}
