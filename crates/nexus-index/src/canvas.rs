//! Metadata-only Obsidian Canvas reading (issue #144), JSON Canvas 1.0.
//!
//! Only structure is kept: stable node ids, node types, the vault-relative
//! path of `file` nodes, and directed edges between node ids. Text-card
//! bodies, link URLs, group and edge labels, colors and geometry are never
//! returned from here, so they can never reach the graph. Nothing is
//! fetched, embedded or executed.

use std::collections::HashSet;
use std::path::Path;

pub fn is_canvas(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("canvas"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CanvasNodeKind {
    /// References a vault file (vault-relative path as written).
    File(String),
    /// A text card; its body is deliberately not captured.
    Text,
    /// A web link card; the URL is deliberately not captured.
    Link,
    Group,
    /// A type this reader does not know; kept as an id-only node.
    Other,
}

impl CanvasNodeKind {
    pub fn label(&self) -> &'static str {
        match self {
            CanvasNodeKind::File(_) => "file",
            CanvasNodeKind::Text => "text",
            CanvasNodeKind::Link => "link",
            CanvasNodeKind::Group => "group",
            CanvasNodeKind::Other => "other",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanvasNode {
    pub id: String,
    pub kind: CanvasNodeKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanvasEdge {
    pub id: String,
    pub from: String,
    pub to: String,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CanvasDoc {
    pub nodes: Vec<CanvasNode>,
    pub edges: Vec<CanvasEdge>,
    /// Content-free diagnostic codes (`canvas_duplicate_id`,
    /// `canvas_edge_dangling`, `canvas_invalid_node`, `canvas_invalid_edge`).
    pub diagnostics: Vec<&'static str>,
}

/// Parses a canvas document. Malformed JSON is an `Err` with a reason code;
/// structurally odd entries degrade to diagnostics rather than failing.
pub fn parse(text: &str) -> Result<CanvasDoc, &'static str> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|_| "canvas_malformed_json")?;
    let obj = value.as_object().ok_or("canvas_not_an_object")?;
    let mut doc = CanvasDoc::default();
    let mut seen = HashSet::new();

    for raw in obj
        .get("nodes")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
    {
        let Some(id) = raw
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        else {
            doc.diagnostics.push("canvas_invalid_node");
            continue;
        };
        if !seen.insert(id.to_string()) {
            doc.diagnostics.push("canvas_duplicate_id");
            continue; // first declaration wins
        }
        let kind = match raw.get("type").and_then(|v| v.as_str()) {
            Some("file") => match raw.get("file").and_then(|v| v.as_str()) {
                Some(f) if !f.is_empty() => CanvasNodeKind::File(f.to_string()),
                _ => {
                    doc.diagnostics.push("canvas_invalid_node");
                    CanvasNodeKind::Other
                }
            },
            Some("text") => CanvasNodeKind::Text,
            Some("link") => CanvasNodeKind::Link,
            Some("group") => CanvasNodeKind::Group,
            _ => CanvasNodeKind::Other,
        };
        doc.nodes.push(CanvasNode {
            id: id.to_string(),
            kind,
        });
    }

    let mut seen_edges = HashSet::new();
    for raw in obj
        .get("edges")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
    {
        let field = |k: &str| raw.get(k).and_then(|v| v.as_str()).map(str::to_string);
        let (Some(id), Some(from), Some(to)) = (field("id"), field("fromNode"), field("toNode"))
        else {
            doc.diagnostics.push("canvas_invalid_edge");
            continue;
        };
        if !seen_edges.insert(id.clone()) {
            doc.diagnostics.push("canvas_duplicate_id");
            continue;
        }
        if !seen.contains(&from) || !seen.contains(&to) {
            doc.diagnostics.push("canvas_edge_dangling");
            continue;
        }
        doc.edges.push(CanvasEdge { id, from, to });
    }
    Ok(doc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_structure_and_drops_every_body_and_url() {
        let text = r#"{
          "nodes": [
            {"id":"a","type":"file","file":"Projects/Api.md","x":0,"y":0,"width":1,"height":1},
            {"id":"b","type":"text","text":"SECRET-BODY","x":0,"y":0,"width":1,"height":1},
            {"id":"c","type":"link","url":"https://internal.example/secret","x":0,"y":0,"width":1,"height":1},
            {"id":"g","type":"group","label":"Private label","x":0,"y":0,"width":1,"height":1},
            {"id":"a","type":"text","text":"dup"}
          ],
          "edges": [
            {"id":"e1","fromNode":"a","toNode":"b","label":"edge label"},
            {"id":"e2","fromNode":"a","toNode":"zzz"},
            {"id":"e3","fromNode":"c"}
          ]
        }"#;
        let doc = parse(text).unwrap();
        assert_eq!(doc.nodes.len(), 4);
        assert_eq!(
            doc.nodes[0].kind,
            CanvasNodeKind::File("Projects/Api.md".into())
        );
        assert_eq!(
            doc.edges,
            vec![CanvasEdge {
                id: "e1".into(),
                from: "a".into(),
                to: "b".into()
            }]
        );
        assert_eq!(
            doc.diagnostics,
            vec![
                "canvas_duplicate_id",
                "canvas_edge_dangling",
                "canvas_invalid_edge"
            ]
        );
        let dump = format!("{doc:?}");
        for secret in [
            "SECRET-BODY",
            "internal.example",
            "Private label",
            "edge label",
        ] {
            assert!(!dump.contains(secret), "{secret} leaked into parsed canvas");
        }
    }

    #[test]
    fn malformed_json_is_a_reason_code() {
        assert_eq!(parse("{nodes:").unwrap_err(), "canvas_malformed_json");
        assert_eq!(parse("[]").unwrap_err(), "canvas_not_an_object");
    }
}
