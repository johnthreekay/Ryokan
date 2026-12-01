//! The component macros in `templates/ui.html` and the templates that
//! call them.
//!
//! Two things a compile does not catch:
//!
//! 1. **A macro parameter hiding a template's own value.** The content
//!    of a `{% call ui::x(...) %}` block is expanded inside the macro,
//!    so it sees the macro's parameters. A parameter named like a value
//!    the template uses replaces that value inside the block, silently:
//!    `ui::field` once had a `hint` parameter, and the series page's
//!    numbering hint, included inside a field, rendered the field's
//!    hint instead of its own. Every parameter therefore has a name no
//!    template uses for its own data, and this test fails when a
//!    template starts using one anywhere but as a named argument to a
//!    `ui::` call.
//!
//! 2. **A hand-written copy of a component.** A dialog shell or a
//!    setting row written out in a page works, but it is a copy that
//!    can drift from the macro (the dialogs had five ways to close
//!    before there was one). Every one of those is a macro call now;
//!    this keeps it so.

use std::path::{Path, PathBuf};

fn templates_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("templates")
}

fn html_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read templates dir") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            html_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "html") {
            out.push(path);
        }
    }
}

/// Template text with `{# ... #}` comments removed.
fn without_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("{#") {
        out.push_str(&rest[..start]);
        match rest[start..].find("#}") {
            Some(end) => rest = &rest[start + end + 2..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

/// The inside of every `{{ ... }}` and `{% ... %}` in the text.
fn tags(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text;
    loop {
        let expr = rest.find("{{");
        let block = rest.find("{%");
        let (start, close) = match (expr, block) {
            (Some(e), Some(b)) if e < b => (e, "}}"),
            (Some(e), None) => (e, "}}"),
            (_, Some(b)) => (b, "%}"),
            (None, None) => return out,
        };
        let body = &rest[start + 2..];
        let Some(end) = body.find(close) else {
            return out;
        };
        out.push(&body[..end]);
        rest = &body[end + 2..];
    }
}

/// A tag's code with its string literals blanked, so a word inside a
/// label or a hint is not mistaken for an identifier.
fn without_strings(tag: &str) -> String {
    let mut out = String::with_capacity(tag.len());
    let mut in_string = false;
    let mut escaped = false;
    for c in tag.chars() {
        if in_string {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            out.push(' ');
        } else {
            if c == '"' {
                in_string = true;
                out.push(' ');
            } else {
                out.push(c);
            }
        }
    }
    out
}

fn is_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Byte offsets where `name` appears in `code` as a whole identifier.
fn uses_of(code: &str, name: &str) -> Vec<usize> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(pos) = code[from..].find(name) {
        let at = from + pos;
        let before = code[..at].chars().next_back();
        let after = code[at + name.len()..].chars().next();
        if !before.is_some_and(is_ident_char) && !after.is_some_and(is_ident_char) {
            out.push(at);
        }
        from = at + name.len();
    }
    out
}

/// Parameter names of every macro defined in `ui.html`.
fn macro_params(ui: &str) -> Vec<String> {
    let mut out = Vec::new();
    for tag in tags(&without_comments(ui)) {
        let tag = tag.trim().trim_matches('-').trim();
        let Some(sig) = tag.strip_prefix("macro ") else {
            continue;
        };
        let open = sig.find('(').expect("macro has a parameter list");
        let close = sig.rfind(')').expect("macro parameter list closes");
        for param in without_strings(&sig[open + 1..close]).split(',') {
            let name = param.split('=').next().unwrap_or("").trim();
            if !name.is_empty() {
                out.push(name.to_string());
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Every place a template's code uses one of `params` as an identifier
/// of its own: (parameter, the tag it is in). `name = value` in a
/// `ui::` call is the one place a parameter's name belongs.
fn shadowing_uses(template: &str, params: &[String]) -> Vec<(String, String)> {
    let text = without_comments(template);
    let mut out = Vec::new();
    for tag in tags(&text) {
        let code = without_strings(tag);
        let calls_ui = code.contains("ui::");
        for param in params {
            for at in uses_of(&code, param) {
                let after = code[at + param.len()..].trim_start();
                let named_arg = after.starts_with('=') && !after.starts_with("==");
                if calls_ui && named_arg {
                    continue;
                }
                out.push((param.clone(), tag.trim().to_string()));
            }
        }
    }
    out
}

/// The check has to see the case it exists for, and not the uses that
/// are fine.
#[test]
fn the_check_tells_a_shadowed_value_from_a_named_argument() {
    let params = vec!["field_hint".to_string(), "dialog_id".to_string()];
    let template = concat!(
        "{# field_hint in a comment is not code #}\n",
        "{% call ui::field(\"A field_hint in a label\", field_hint = \"text\") %}\n",
        "  <input value=\"{{ field_hint }}\">\n",
        "  {% if dialog_id == 3 %}x{% endif %}\n",
        "  {{ my_field_hint }} {{ field_hints }}\n",
        "{% endcall %}\n",
    );
    let found = shadowing_uses(template, &params);
    assert_eq!(
        found,
        vec![
            ("field_hint".to_string(), "field_hint".to_string()),
            ("dialog_id".to_string(), "if dialog_id == 3".to_string()),
        ],
        "only the value read inside the block and the comparison are uses of a template's own value"
    );
}

#[test]
fn no_template_uses_a_macro_parameter_name_for_its_own_value() {
    let dir = templates_dir();
    let ui = std::fs::read_to_string(dir.join("ui.html")).expect("read ui.html");
    let params = macro_params(&ui);
    assert!(
        params.iter().any(|p| p == "dialog_id") && params.iter().any(|p| p == "field_hint"),
        "the parameter list did not parse: {params:?}"
    );

    let mut files = Vec::new();
    html_files(&dir, &mut files);
    let mut problems = Vec::new();
    for file in files {
        if file.file_name().is_some_and(|n| n == "ui.html") {
            continue;
        }
        let text = std::fs::read_to_string(&file).expect("read template");
        for (param, tag) in shadowing_uses(&text, &params) {
            problems.push(format!(
                "{}: `{}` in `{}`",
                file.strip_prefix(&dir).unwrap_or(&file).display(),
                param,
                tag
            ));
        }
    }
    assert!(
        problems.is_empty(),
        "a template uses a name that is also a `ui.html` macro parameter. Inside a `ui::` block \
         that name means the macro's argument, not the template's value. Rename one of them:\n{}",
        problems.join("\n")
    );
}

#[test]
fn dialogs_and_setting_rows_are_macro_calls_not_copies() {
    let dir = templates_dir();
    let mut files = Vec::new();
    html_files(&dir, &mut files);
    let mut problems = Vec::new();
    for file in files {
        if file.file_name().is_some_and(|n| n == "ui.html") {
            continue;
        }
        let text = without_comments(&std::fs::read_to_string(&file).expect("read template"));
        for (needle, instead) in [
            ("class=\"modal-backdrop", "ui::modal or ui::modal_shell"),
            ("class=\"setting-row\"", "ui::setting_row"),
        ] {
            if text.contains(needle) {
                problems.push(format!(
                    "{}: hand-written `{}`; use {}",
                    file.strip_prefix(&dir).unwrap_or(&file).display(),
                    needle,
                    instead
                ));
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
