//! Reads `flake.lock` JSON as Nix writes it.
//!
//! Nix names nodes depth-first and disambiguates collisions with `_2`, `_3`,
//! etc., so every lookup traverses each node's `inputs` mapping rather than
//! indexing `nodes` directly by input name. `follows` paths (JSON arrays) are
//! references to another input's node and are never treated as direct inputs
//! of their own.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use crate::flake_ref::{self, FlakeRef};

/// A direct input of the lock's root node.
#[derive(Debug, Clone, PartialEq)]
pub struct DirectInput<'a> {
    pub name: String,
    pub key: String,
    pub node: &'a Value,
}

/// A transitive node reachable below the root's direct inputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransitiveNode {
    pub key: String,
    pub path: Vec<String>,
    pub parent: String,
}

/// The key of the lock's root node (defaulting to `"root"` when absent).
pub fn root_key(lock: &Value) -> Option<&str> {
    match lock.get("root") {
        None => Some("root"),
        Some(value) => value.as_str(),
    }
}

/// Returns the node object at `key`.
pub fn node<'a>(lock: &'a Value, key: &str) -> Option<&'a Value> {
    lock.get("nodes")?.get(key)
}

fn node_inputs<'a>(lock: &'a Value, key: &str) -> Option<&'a serde_json::Map<String, Value>> {
    node(lock, key)?.get("inputs")?.as_object()
}

/// Whether a node has `"flake": false` (a non-flake source tree).
pub fn non_flake(node: &Value) -> bool {
    node.get("flake") == Some(&Value::Bool(false))
}

/// The GitHub repository a node names from `original`, falling back to `locked`
/// (e.g. for `indirect` inputs).
pub fn reference(node: &Value) -> Option<FlakeRef> {
    node.get("original")
        .and_then(flake_ref::repository)
        .or_else(|| node.get("locked").and_then(flake_ref::repository))
}

/// The revision a node is locked at (`locked.rev`).
pub fn locked_rev(node: &Value) -> Option<&str> {
    node.get("locked")?.get("rev")?.as_str()
}

/// The revision pinned in `original.rev`, if any.
pub fn pinned_rev(node: &Value) -> Option<&str> {
    node.get("original")?.get("rev")?.as_str()
}

fn is_valid_input_value(v: &Value) -> bool {
    v.is_string()
        || v.as_array()
            .is_some_and(|items| items.iter().all(Value::is_string))
}

/// Validates a `flake.lock` JSON value, returning any structural problems.
pub fn problems(lock: &Value) -> Vec<String> {
    let Some(obj) = lock.as_object() else {
        return vec!["isn't an object".to_owned()];
    };
    let Some(nodes) = obj.get("nodes").and_then(Value::as_object) else {
        return vec!["has no nodes object".to_owned()];
    };
    let Some(root) = root_key(lock) else {
        return vec!["names no root node".to_owned()];
    };
    if !nodes.get(root).is_some_and(Value::is_object) {
        return vec![format!("lacks its root node {root}")];
    }

    let sorted_nodes: BTreeMap<&str, &Value> = nodes.iter().map(|(k, v)| (k.as_str(), v)).collect();

    let shape_errors = sorted_nodes.iter().filter_map(|(k, n)| {
        let valid_node = n.as_object().is_some_and(|node_obj| {
            node_obj.get("inputs").is_none_or(|inputs| {
                inputs
                    .as_object()
                    .is_some_and(|m| m.values().all(is_valid_input_value))
            })
        });
        if valid_node {
            None
        } else {
            Some(format!(
                "node {k} isn't an object whose inputs map each name to a node key or a follows path"
            ))
        }
    });

    let missing_ref_errors = sorted_nodes.iter().flat_map(|(k, n)| {
        let inputs: BTreeMap<&str, &Value> = n
            .get("inputs")
            .and_then(Value::as_object)
            .map(|m| m.iter().map(|(ik, iv)| (ik.as_str(), iv)).collect())
            .unwrap_or_default();
        inputs.into_iter().filter_map(move |(input_name, v)| {
            let target_key = v.as_str()?;
            if nodes.contains_key(target_key) {
                None
            } else {
                Some(format!(
                    "node {k}'s input {input_name} names the node {target_key}, which the lock lacks"
                ))
            }
        })
    });

    shape_errors.chain(missing_ref_errors).collect()
}

/// The root's direct inputs in sorted input-name order, omitting `follows` paths.
pub fn direct_inputs<'a>(lock: &'a Value) -> Vec<DirectInput<'a>> {
    let Some(root) = root_key(lock) else {
        return Vec::new();
    };
    let Some(inputs) = node_inputs(lock, root) else {
        return Vec::new();
    };
    let sorted: BTreeMap<&str, &Value> = inputs.iter().map(|(k, v)| (k.as_str(), v)).collect();
    sorted
        .into_iter()
        .filter_map(|(input_name, v)| {
            let key = v.as_str()?;
            let n = node(lock, key)?;
            Some(DirectInput {
                name: input_name.to_owned(),
                key: key.to_owned(),
                node: n,
            })
        })
        .collect()
}

/// Depth-first traversal of every node below the root's own direct inputs.
///
/// Each node is returned at most once, at its first path from the root, with
/// `follows` paths skipped.
pub fn transitive_nodes(lock: &Value) -> Vec<TransitiveNode> {
    let Some(root) = root_key(lock) else {
        return Vec::new();
    };
    let children_of = |key: &str, path: &[String]| -> Vec<TransitiveNode> {
        let Some(inputs) = node_inputs(lock, key) else {
            return Vec::new();
        };
        let sorted: BTreeMap<&str, &Value> = inputs.iter().map(|(k, v)| (k.as_str(), v)).collect();
        sorted
            .into_iter()
            .filter_map(|(input_name, v)| {
                let target_key = v.as_str()?;
                let next_path = path
                    .iter()
                    .cloned()
                    .chain(std::iter::once(input_name.to_owned()))
                    .collect();
                Some(TransitiveNode {
                    key: target_key.to_owned(),
                    path: next_path,
                    parent: key.to_owned(),
                })
            })
            .collect()
    };

    fn dfs(
        lock_root: &str,
        children_of: &impl Fn(&str, &[String]) -> Vec<TransitiveNode>,
        mut stack: Vec<TransitiveNode>,
        mut seen: BTreeSet<String>,
        mut found: Vec<TransitiveNode>,
    ) -> Vec<TransitiveNode> {
        while let Some(entry) = stack.pop() {
            if seen.insert(entry.key.clone()) {
                let next_children = children_of(&entry.key, &entry.path);
                stack.extend(next_children.into_iter().rev());
                if entry.parent != lock_root {
                    found.push(entry);
                }
            }
        }
        found
    }

    let initial_stack: Vec<TransitiveNode> = children_of(root, &[]).into_iter().rev().collect();
    let seen = BTreeSet::from([root.to_owned()]);
    dfs(root, &children_of, initial_stack, seen, Vec::new())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn shadowed_lock() -> Value {
        let text = include_str!("../test/resources/lock-with-a-shadowed-input-name.json");
        serde_json::from_str(text).unwrap_or(Value::Null)
    }

    #[test]
    fn direct_inputs_resolve_through_root_inputs() {
        let lock = shadowed_lock();
        let pairs: Vec<(String, String)> = direct_inputs(&lock)
            .into_iter()
            .map(|d| (d.name, d.key))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("app".to_owned(), "app".to_owned()),
                ("gears".to_owned(), "gears_2".to_owned()),
                ("nixpkgs".to_owned(), "nixpkgs".to_owned()),
            ]
        );
        let gears = direct_inputs(&lock).into_iter().find(|d| d.name == "gears");
        assert_eq!(
            gears.and_then(|d| locked_rev(d.node)),
            Some("2222222222222222222222222222222222222222")
        );
    }

    #[test]
    fn transitive_nodes_skip_follows_and_root_children() {
        let lock = shadowed_lock();
        assert_eq!(
            transitive_nodes(&lock),
            vec![
                TransitiveNode {
                    key: "gears".to_owned(),
                    path: vec!["app".to_owned(), "gears".to_owned()],
                    parent: "app".to_owned(),
                },
                TransitiveNode {
                    key: "systems".to_owned(),
                    path: vec!["app".to_owned(), "systems".to_owned()],
                    parent: "app".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn problems_detects_missing_node() {
        let mut lock = shadowed_lock();
        assert!(problems(&lock).is_empty());
        if let Some(root_inputs) = lock
            .pointer_mut("/nodes/root/inputs")
            .and_then(Value::as_object_mut)
        {
            root_inputs.insert("gears".to_owned(), json!("gears_9"));
        }
        assert_eq!(
            problems(&lock),
            vec!["node root's input gears names the node gears_9, which the lock lacks"]
        );
    }
}
