//! Templates for merge proposal texts, shared by the publisher and janitor-admin.

use janitor_types::Campaign;
use minijinja::{Environment, Value};
use serde::Serialize;
use silver_platter::publish::DescriptionFormat;
use std::path::Path;

fn debdiff_is_empty(debdiff: &str) -> Result<bool, minijinja::Error> {
    Ok(crate::debdiff::debdiff_is_empty(debdiff))
}

fn markdownify_debdiff(debdiff: &str) -> Result<String, minijinja::Error> {
    Ok(crate::debdiff::markdownify_debdiff(debdiff))
}

fn parseaddr(addr: &str) -> Result<Value, minijinja::Error> {
    let (name, email) = debian_changelog::parseaddr(addr);

    Ok(if let Some(name) = name {
        minijinja::Value::from_iter(vec![Value::from(name), Value::from(email)])
    } else {
        minijinja::Value::from_iter(vec![Value::from(()), Value::from(email)])
    })
}

/// Load the templates in `path`, with `external_url` as a global.
pub fn load_template_env(path: &Path, external_url: Option<&url::Url>) -> Environment<'static> {
    let mut environment = Environment::new();
    environment.set_loader(minijinja::path_loader(path));
    environment.set_trim_blocks(true);
    environment.set_lstrip_blocks(true);

    environment.add_function("debdiff_is_empty", debdiff_is_empty);
    environment.add_function("markdownify_debdiff", markdownify_debdiff);
    environment.add_function("parseaddr", parseaddr);
    environment.add_global(
        "external_url",
        external_url.map(|url| url.as_str().trim_end_matches('/').to_string()),
    );
    environment
}

/// Render the merge proposal description of `campaign` from its template.
pub fn render_description(
    env: &Environment,
    campaign: &Campaign,
    format: DescriptionFormat,
    variables: impl Serialize,
) -> Result<String, minijinja::Error> {
    let extension = if format == DescriptionFormat::Markdown {
        "md"
    } else {
        "txt"
    };
    env.get_template(&format!("{}.{}", campaign, extension))?
        .render(variables)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_templates_are_not_html_escaped() {
        let mut env = load_template_env(Path::new("."), None);
        let context = serde_json::json!({"value": "debian/upstream & <b>"});
        for name in ["title", "commit_message"] {
            let rendered = env.render_named_str(name, "{{ value }}", &context).unwrap();
            assert_eq!(rendered, "debian/upstream & <b>", "{}", name);
        }
        for name in ["lintian-fixes.md", "lintian-fixes.txt"] {
            env.add_template(name, "{{ value }}").unwrap();
            let rendered = env.get_template(name).unwrap().render(&context).unwrap();
            assert_eq!(rendered, "debian/upstream & <b>", "{}", name);
        }
    }
}
