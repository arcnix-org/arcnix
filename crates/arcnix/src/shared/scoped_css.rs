//! Confines a style sheet to a subtree without `@scope`.
//!
//! WKWebView on macOS 13 stays on WebKit 16 even when a newer Safari is
//! installed. That WebKit has no `@scope` (it arrived with Safari 17.4) and
//! drops such blocks entirely. Prefixing every selector with a
//! zero-specificity `:where(root)` ancestor gives the same result as
//! `@scope (root)` for selectors that don't name the root itself.

/// At-rules whose blocks hold style rules. Others, such as `@keyframes` or
/// `@font-face`, are copied unchanged.
const GROUPING_RULES: [&str; 4] = ["media", "supports", "container", "layer"];

/// Returns `css` with every style rule limited to descendants of `root`.
pub(crate) fn scope(css: &str, root: &str) -> String {
    let root = format!(":where({root})");
    let mut out = String::with_capacity(css.len() * 2);
    rules(css, &root, &mut out);
    out
}

fn rules(mut css: &str, root: &str, out: &mut String) {
    loop {
        css = skip_trivia(css);
        let Some(head_end) = find_top(css, b"{;") else {
            out.push_str(css);
            return;
        };
        let head = css[..head_end].trim();
        if css.as_bytes()[head_end] == b';' {
            // Statements such as `@import` or `@layer a, b;`.
            out.push_str(head);
            out.push(';');
            css = &css[head_end + 1..];
            continue;
        }
        let block = &css[head_end + 1..];
        let block_end = find_top(block, b"}").unwrap_or(block.len());
        let body = &block[..block_end];
        if let Some(at_rule) = head.strip_prefix('@') {
            let name = at_rule
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase();
            out.push_str(head);
            out.push('{');
            if GROUPING_RULES.contains(&name.as_str()) {
                rules(body, root, out);
            } else {
                out.push_str(body);
            }
        } else {
            for (index, selector) in split_top(head, b',').enumerate() {
                if index > 0 {
                    out.push(',');
                }
                let selector = selector.trim();
                if selector.contains(":scope") {
                    out.push_str(&selector.replace(":scope", root));
                } else {
                    out.push_str(root);
                    out.push(' ');
                    out.push_str(selector);
                }
            }
            out.push('{');
            out.push_str(body);
        }
        out.push('}');
        css = block.get(block_end + 1..).unwrap_or_default();
    }
}

fn skip_trivia(mut css: &str) -> &str {
    loop {
        css = css.trim_start();
        match css.strip_prefix("/*") {
            Some(comment) => css = comment.find("*/").map_or("", |end| &comment[end + 2..]),
            None => return css,
        }
    }
}

/// Byte index of the first `stop` byte outside comments, strings and nested
/// brackets.
fn find_top(css: &str, stop: &[u8]) -> Option<usize> {
    let bytes = css.as_bytes();
    let mut depth = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i = css[i + 2..]
                    .find("*/")
                    .map_or(bytes.len(), |end| i + end + 4);
                continue;
            }
            quote @ (b'"' | b'\'') => {
                i += 1;
                while i < bytes.len() && bytes[i] != quote {
                    i += if bytes[i] == b'\\' { 2 } else { 1 };
                }
            }
            byte if depth == 0 && stop.contains(&byte) => return Some(i),
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }
    None
}

fn split_top(list: &str, separator: u8) -> impl Iterator<Item = &str> {
    let mut rest = Some(list);
    std::iter::from_fn(move || {
        let current = rest?;
        match find_top(current, &[separator]) {
            Some(i) => {
                rest = Some(&current[i + 1..]);
                Some(&current[..i])
            }
            None => {
                rest = None;
                Some(current)
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::scope;

    const ROOT: &str = ".a, .b";

    #[test]
    fn prefixes_each_selector_in_a_list() {
        assert_eq!(
            scope(".x .y{color:red} .z, .w > i{margin:0}", ROOT),
            ":where(.a, .b) .x .y{color:red}:where(.a, .b) .z,:where(.a, .b) .w > i{margin:0}"
        );
    }

    #[test]
    fn keeps_commas_inside_functional_pseudo_classes_and_strings() {
        assert_eq!(
            scope(r#".x:is(.p, .q)[title="a,b{"]::after{content:"},{"}"#, ROOT),
            r#":where(.a, .b) .x:is(.p, .q)[title="a,b{"]::after{content:"},{"}"#
        );
    }

    #[test]
    fn descends_into_grouping_rules_and_copies_the_rest() {
        assert_eq!(
            scope(
                "@media (forced-colors:active){.x{color:Highlight}}\
                 @keyframes spin{from{opacity:0}to{opacity:1}}\
                 @supports not selector(::-webkit-scrollbar){.y{scrollbar-width:thin}}\
                 @container c (height < 36px){.z{width:1px}}",
                ROOT
            ),
            "@media (forced-colors:active){:where(.a, .b) .x{color:Highlight}}\
             @keyframes spin{from{opacity:0}to{opacity:1}}\
             @supports not selector(::-webkit-scrollbar){:where(.a, .b) .y{scrollbar-width:thin}}\
             @container c (height < 36px){:where(.a, .b) .z{width:1px}}"
        );
    }

    #[test]
    fn drops_comments_between_rules_and_keeps_statements() {
        assert_eq!(
            scope("/* a { b } */ @layer one, two; /* c */ .x{top:0}", ROOT),
            "@layer one, two;:where(.a, .b) .x{top:0}"
        );
    }

    #[test]
    fn replaces_explicit_scope_references() {
        assert_eq!(
            scope(":scope > .x{top:0}", ROOT),
            ":where(.a, .b) > .x{top:0}"
        );
    }

    #[test]
    fn scopes_the_sapid_structural_sheet() {
        let css = scope(sapid::STRUCTURAL_CSS, ROOT);
        assert!(!css.contains("@scope"));
        assert_eq!(css.matches('{').count(), css.matches('}').count());
        assert!(css.contains(
            ":where(.a, .b) .sapid-segmented-control:where(:not(.sapid-unstyled)) .sapid-segment input{position:absolute;"
        ));
        assert!(css.contains("@keyframes sapid-progress-stripes{to{background-position:16px 0}}"));
        // Every style rule outside @keyframes now starts with the root.
        let unscoped = css
            .split('}')
            .map(|rule| rule.trim_start_matches(['{', '}', '\n', ' ']))
            .filter(|rule| rule.starts_with(".sapid"))
            .count();
        assert_eq!(unscoped, 0);
    }
}
