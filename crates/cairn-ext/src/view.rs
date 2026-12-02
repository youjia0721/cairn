//! The declarative view protocol (specification §6.2, third-party interfaces).
//!
//! A component cannot ship GPUI code: that would mean linking a view library
//! across the boundary, and the paper's rule for crossing it is "schema plus
//! bytes". So a panel is described as *data* — a small JSON tree — and the host
//! interprets it with widgets it already has.
//!
//! The protocol is deliberately not HTML and not CSS. A third-party panel gets
//! the host's typography, spacing and colours because it names semantic roles
//! (`heading`, `key_value`, `badge`, `tone: "warning"`) and not pixel values.
//! That is what keeps a component authored this year looking like the
//! application next year, and it is also what makes the output safe to render:
//! there is no markup to inject, no style to smuggle a URL through, and no
//! string in this tree is ever treated as code.
//!
//! ## Shape
//!
//! ```json
//! {"type": "column", "gap": "md", "children": [
//!   {"type": "heading", "text": "Cluster"},
//!   {"type": "key_value", "rows": [{"label": "Objects", "value": "42"}]},
//!   {"type": "list", "title": "Namespaces", "items": ["default", "kube-system"]}
//! ]}
//! ```
//!
//! ## Limits
//!
//! A tree is untrusted input, so [`parse`] refuses one that is too deep, too
//! large, or carries a text run longer than [`MAX_TEXT`]. The renderer walks a
//! validated tree only; it never reparses JSON per element.
//!
//! ## What this is not
//!
//! There are no event handlers. A declarative panel is a pure function of the
//! values currently bound in the context: to change what it shows, a component
//! changes what it provides. Wiring clicks back across the boundary would mean
//! a reverse channel with its own capability story, and that is not in this
//! build (see §10 of `docs/EXTENSIONS.md`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Schema id a panel's value must carry. Consumers check this before parsing.
pub const VIEW_SCHEMA: &str = "cairn.view/panel.v1";

/// Renderer id the host registers for this protocol. A panel that declares a
/// `view` key is routed here; the id is reserved and cannot be claimed by a
/// component.
pub const VIEW_RENDERER: &str = "cairn.view";

/// Maximum nesting depth. Two levels of container plus a group is already
/// unusual; ten is generous and still bounded.
pub const MAX_DEPTH: usize = 8;
/// Maximum number of nodes in one tree.
pub const MAX_NODES: usize = 400;
/// Maximum length of one text run, in bytes.
pub const MAX_TEXT: usize = 4096;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tone {
    #[default]
    Default,
    Muted,
    Faint,
    Accent,
    Success,
    Warning,
    Danger,
    Info,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Gap {
    None,
    #[default]
    Sm,
    Md,
    Lg,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct KeyValueRow {
    pub label: String,
    pub value: String,
    #[serde(default)]
    pub tone: Tone,
}

/// One node of a panel tree. `type` is the discriminant, and the tag names are
/// the protocol: adding a variant is a schema-major change, renaming one is not
/// allowed at all.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ViewNode {
    /// Section title.
    Heading { text: String },
    /// Body text. `mono` is for identifiers, not for prose.
    Text {
        text: String,
        #[serde(default)]
        tone: Tone,
        #[serde(default)]
        mono: bool,
    },
    /// A short status chip on its own line.
    Badge { text: String, #[serde(default)] tone: Tone },
    /// Horizontal rule.
    Divider,
    /// Vertical stack.
    Column {
        #[serde(default)]
        children: Vec<ViewNode>,
        #[serde(default)]
        gap: Gap,
    },
    /// Horizontal stack.
    Row {
        #[serde(default)]
        children: Vec<ViewNode>,
        #[serde(default)]
        gap: Gap,
    },
    /// Bulleted list of short strings.
    List {
        #[serde(default)]
        title: String,
        #[serde(default)]
        items: Vec<String>,
    },
    /// Aligned label/value rows. The host owns the column widths.
    KeyValue {
        #[serde(default)]
        title: String,
        #[serde(default)]
        rows: Vec<KeyValueRow>,
    },
    /// A titled box around other nodes, for visual grouping only.
    Group {
        title: String,
        #[serde(default)]
        children: Vec<ViewNode>,
        #[serde(default)]
        tone: Tone,
    },
}

impl ViewNode {
    /// Children of a container node; empty for leaves. Used by the validator and
    /// by anything that needs to walk the tree without matching every variant.
    pub fn children(&self) -> &[ViewNode] {
        match self {
            ViewNode::Column { children, .. }
            | ViewNode::Row { children, .. }
            | ViewNode::Group { children, .. } => children,
            _ => &[],
        }
    }

    fn text_runs(&self) -> Vec<&str> {
        match self {
            ViewNode::Heading { text } | ViewNode::Badge { text, .. } => vec![text.as_str()],
            ViewNode::Text { text, .. } => vec![text.as_str()],
            ViewNode::List { title, items } => {
                let mut runs = vec![title.as_str()];
                runs.extend(items.iter().map(String::as_str));
                runs
            }
            ViewNode::KeyValue { title, rows } => {
                let mut runs = vec![title.as_str()];
                for row in rows {
                    runs.push(row.label.as_str());
                    runs.push(row.value.as_str());
                }
                runs
            }
            ViewNode::Group { title, .. } => vec![title.as_str()],
            ViewNode::Divider | ViewNode::Column { .. } | ViewNode::Row { .. } => Vec::new(),
        }
    }
}

/// Parse and validate a panel tree.
///
/// Errors are meant to be shown to the component's author, so they carry the
/// path to the offending node rather than just "invalid".
pub fn parse(payload: &Value) -> Result<ViewNode, String> {
    let node: ViewNode = serde_json::from_value(payload.clone())
        .map_err(|error| format!("not a {VIEW_SCHEMA} tree: {error}"))?;
    let mut nodes = 0usize;
    check(&node, "root", 1, &mut nodes)?;
    Ok(node)
}

fn check(node: &ViewNode, path: &str, depth: usize, nodes: &mut usize) -> Result<(), String> {
    *nodes += 1;
    if *nodes > MAX_NODES {
        return Err(format!("tree has more than {MAX_NODES} nodes"));
    }
    if depth > MAX_DEPTH {
        return Err(format!("{path}: nested deeper than {MAX_DEPTH} levels"));
    }
    for (index, run) in node.text_runs().iter().enumerate() {
        if run.len() > MAX_TEXT {
            return Err(format!(
                "{path}: text #{index} is {} bytes, over the {MAX_TEXT} byte limit",
                run.len()
            ));
        }
    }
    for (index, child) in node.children().iter().enumerate() {
        check(child, &format!("{path}.children[{index}]"), depth + 1, nodes)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_well_formed_tree_parses() {
        let tree = json!({
            "type": "column",
            "gap": "md",
            "children": [
                {"type": "heading", "text": "Cluster"},
                {"type": "key_value", "rows": [{"label": "Objects", "value": "42"}]},
                {"type": "divider"},
                {"type": "row", "children": [
                    {"type": "badge", "text": "live", "tone": "success"},
                    {"type": "text", "text": "demo", "tone": "muted", "mono": true}
                ]}
            ]
        });
        let node = parse(&tree).expect("valid tree");
        assert_eq!(node.children().len(), 4);
    }

    #[test]
    fn an_unknown_node_type_is_an_error_not_a_blank_panel() {
        let error = parse(&json!({"type": "buton", "text": "oops"})).expect_err("typo");
        assert!(error.contains("buton"), "{error}");
    }

    #[test]
    fn depth_is_bounded() {
        let mut node = json!({"type": "text", "text": "leaf"});
        for _ in 0..MAX_DEPTH {
            node = json!({"type": "column", "children": [node]});
        }
        let error = parse(&node).expect_err("too deep");
        assert!(error.contains("nested deeper"), "{error}");
    }

    #[test]
    fn node_count_is_bounded() {
        let children: Vec<Value> = (0..MAX_NODES)
            .map(|index| json!({"type": "text", "text": index.to_string()}))
            .collect();
        let error = parse(&json!({"type": "column", "children": children})).expect_err("too wide");
        assert!(error.contains("more than"), "{error}");
    }

    #[test]
    fn oversized_text_is_refused() {
        let error = parse(&json!({"type": "text", "text": "x".repeat(MAX_TEXT + 1)}))
            .expect_err("too long");
        assert!(error.contains("byte limit"), "{error}");
    }

    #[test]
    fn an_empty_column_is_legal() {
        let node = parse(&json!({"type": "column"})).expect("empty container");
        assert!(node.children().is_empty());
    }
}
