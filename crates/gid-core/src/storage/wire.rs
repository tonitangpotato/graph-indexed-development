//! Wire format shared by gid-server and the `remote` client (DESIGN-plan
//! §7.2–7.3). gid-core's `BatchOp` is not serde, so writes travel as [`Op`].

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::graph::{Edge, Node};
use crate::storage::BatchOp;
use crate::task_graph_knowledge::KnowledgeNode;

/// Shared project content that is not graph structure (DESIGN-plan §7.4c):
/// project context, facts, library documents, meeting minutes, project info.
/// Kept beside the graph, never in it — the graph holds tasks, dependencies
/// and task→code edges only; items point at tasks (and tasks at items) by id.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Item {
    pub id: String,
    /// `context` | `fact` | `fact_deleted` | `doc` | `project_info` | …
    pub kind: String,
    #[serde(default)]
    pub title: String,
    /// The text (context document, fact, document text).
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub meta: Value,
    /// Set by the server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

/// Version-table key of an item (nodes use their id; items cannot collide).
pub fn item_key(id: &str) -> String { format!("~{id}") }

/// A write as it travels over the wire (gid-core's `BatchOp` is not serde).
/// `expect` = the node version the writer last saw; `None` = do not check
/// (creating a new node, or a blind write the caller accepts).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    PutNode { node: Node, #[serde(default)] expect: Option<i64> },
    DeleteNode { id: String, #[serde(default)] expect: Option<i64> },
    AddEdge { edge: Edge },
    RemoveEdge { from: String, to: String, relation: String },
    SetTags { id: String, tags: Vec<String>, #[serde(default)] expect: Option<i64> },
    SetMetadata { id: String, metadata: HashMap<String, Value>, #[serde(default)] expect: Option<i64> },
    SetKnowledge { id: String, knowledge: KnowledgeNode, #[serde(default)] expect: Option<i64> },
    PutItem { item: Item, #[serde(default)] expect: Option<i64> },
    DeleteItem { id: String, #[serde(default)] expect: Option<i64> },
}

impl Op {
    /// The node whose version this op checks and bumps (edges and items have none).
    pub fn node(&self) -> Option<(&str, Option<i64>)> {
        match self {
            Op::PutNode { node, expect } => Some((node.id.as_str(), *expect)),
            Op::DeleteNode { id, expect } | Op::SetTags { id, expect, .. }
            | Op::SetMetadata { id, expect, .. } | Op::SetKnowledge { id, expect, .. } => Some((id.as_str(), *expect)),
            Op::AddEdge { .. } | Op::RemoveEdge { .. } | Op::PutItem { .. } | Op::DeleteItem { .. } => None,
        }
    }

    /// The item this op writes.
    pub fn item_id(&self) -> Option<&str> {
        match self {
            Op::PutItem { item, .. } => Some(&item.id),
            Op::DeleteItem { id, .. } => Some(id),
            _ => None,
        }
    }

    /// Version key + expected version, for nodes and items alike.
    pub fn versioned(&self) -> Option<(String, Option<i64>)> {
        match self {
            Op::PutItem { item, expect } => Some((item_key(&item.id), *expect)),
            Op::DeleteItem { id, expect } => Some((item_key(id), *expect)),
            other => other.node().map(|(id, e)| (id.to_string(), e)),
        }
    }

    pub fn is_delete(&self) -> bool { matches!(self, Op::DeleteNode { .. } | Op::DeleteItem { .. }) }

    pub fn set_expect(&mut self, v: Option<i64>) {
        match self {
            Op::PutNode { expect, .. } | Op::DeleteNode { expect, .. } | Op::SetTags { expect, .. }
            | Op::SetMetadata { expect, .. } | Op::SetKnowledge { expect, .. }
            | Op::PutItem { expect, .. } | Op::DeleteItem { expect, .. } => *expect = v,
            Op::AddEdge { .. } | Op::RemoveEdge { .. } => {}
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Op::PutNode { .. } => "put_node",
            Op::DeleteNode { .. } => "delete_node",
            Op::AddEdge { .. } => "add_edge",
            Op::RemoveEdge { .. } => "remove_edge",
            Op::SetTags { .. } => "set_tags",
            Op::SetMetadata { .. } => "set_metadata",
            Op::SetKnowledge { .. } => "set_knowledge",
            Op::PutItem { .. } => "put_item",
            Op::DeleteItem { .. } => "delete_item",
        }
    }

    /// What the change feed records as the target.
    pub fn target(&self) -> String {
        match self {
            Op::AddEdge { edge } => format!("{}→{}:{}", edge.from, edge.to, edge.relation),
            Op::RemoveEdge { from, to, relation } => format!("{from}→{to}:{relation}"),
            Op::PutItem { item, .. } => item.id.clone(),
            Op::DeleteItem { id, .. } => id.clone(),
            _ => self.node().map(|(id, _)| id.to_string()).unwrap_or_default(),
        }
    }

    /// Graph op (None for items: they are not graph structure).
    pub fn into_batch(self) -> Option<BatchOp> {
        Some(match self {
            Op::PutNode { node, .. } => BatchOp::PutNode(node),
            Op::DeleteNode { id, .. } => BatchOp::DeleteNode(id),
            Op::AddEdge { edge } => BatchOp::AddEdge(edge),
            Op::RemoveEdge { from, to, relation } => BatchOp::RemoveEdge { from, to, relation },
            Op::SetTags { id, tags, .. } => BatchOp::SetTags(id, tags),
            Op::SetMetadata { id, metadata, .. } => BatchOp::SetMetadata(id, metadata),
            Op::SetKnowledge { id, knowledge, .. } => BatchOp::SetKnowledge(id, knowledge),
            Op::PutItem { .. } | Op::DeleteItem { .. } => return None,
        })
    }
}

/// A node another writer changed since the caller last saw it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Conflict {
    pub id: String,
    pub expected: Option<i64>,
    /// 0 = the node does not exist (deleted, or never created).
    pub current: i64,
    pub node: Option<Node>,
    /// Set when the conflict is about an item (`id` is the item id).
    #[serde(default)]
    pub is_item: bool,
    #[serde(default)]
    pub item: Option<Item>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Change {
    pub seq: i64,
    pub op: String,
    pub target: String,
    /// Node version after the write (0 for edges and deletes).
    pub version: i64,
    pub by: String,
    pub at: String,
}

/// Code-layer node ids (gid extract): `file:…`, `func:…`, `class:…`, …
/// Code nodes are never shared — each collaborator extracts the same repo —
/// but edges from shared nodes to them are (a task → implements → func), so
/// such an edge may point at a node the server does not have.
pub const CODE_ID_PREFIXES: &[&str] = &["file:", "func:", "class:", "method:", "module:", "const:", "enum:",
                                         "interface:", "trait:", "type:", "struct:", "impl:"];

pub fn is_code_id(id: &str) -> bool { CODE_ID_PREFIXES.iter().any(|p| id.starts_with(p)) }

/// `target` of an edge change: `from→to:relation`.
pub fn parse_edge_target(t: &str) -> Option<(&str, &str, &str)> {
    let (from, rest) = t.split_once('→')?;
    let (to, rel) = rest.split_once(':')?;
    Some((from, to, rel))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ops_roundtrip_and_targets() {
        let ops = vec![
            Op::PutNode { node: Node::new("a", "A"), expect: Some(3) },
            Op::AddEdge { edge: Edge::new("a", "b", "depends_on") },
            Op::SetKnowledge { id: "a".into(), knowledge: KnowledgeNode::default(), expect: None },
        ];
        let j = serde_json::to_string(&ops).unwrap();
        assert!(j.contains(r#""op":"put_node""#) && j.contains(r#""expect":3"#));
        let back: Vec<Op> = serde_json::from_str(&j).unwrap();
        assert_eq!(back[0].node(), Some(("a", Some(3))));
        assert_eq!(back[1].target(), "a→b:depends_on");
        assert_eq!(parse_edge_target(&back[1].target()), Some(("a", "b", "depends_on")));
        assert_eq!(back[2].kind(), "set_knowledge");
        let it = Op::PutItem { item: Item { id: "doc:1".into(), kind: "doc".into(), body: "text".into(), ..Default::default() }, expect: Some(2) };
        let j = serde_json::to_string(&it).unwrap();
        let back: Op = serde_json::from_str(&j).unwrap();
        assert_eq!(back.versioned(), Some(("~doc:1".into(), Some(2))));
        assert_eq!((back.kind(), back.target(), back.node()), ("put_item", "doc:1".to_string(), None));
        assert!(back.into_batch().is_none(), "items never reach the graph");
        // `expect` may be omitted on the wire.
        let o: Op = serde_json::from_str(r#"{"op":"delete_node","id":"x"}"#).unwrap();
        assert_eq!(o.node(), Some(("x", None)));
    }
}
