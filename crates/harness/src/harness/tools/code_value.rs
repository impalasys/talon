// Copyright (C) 2026 Impala Systems, Inc.
// SPDX-License-Identifier: AGPL-3.0-only

//! Talon's JSON boundary for Monty's arena-backed values. Stream aliases into
//! bounded writers instead of cloning or expanding their entire value graph.

use anyhow::{anyhow, Result};
use base64::{engine::general_purpose, Engine as _};
use monty_types::{
    unstable::{child, node, MontyNode, NodeId},
    MontyObject, ObjectRef,
};
use serde::{ser::Error, ser::SerializeMap, ser::SerializeSeq, Serialize, Serializer};
use serde_json::Value;

use super::{
    bounded_monty_display, BoundedByteWriter, MAX_CODE_INLINE_REQUEST_BYTES, MAX_CODE_INPUT_DEPTH,
    MAX_CODE_INPUT_NODES, MAX_CODE_RESULT_BYTES,
};

pub(super) fn result(value: &MontyObject) -> Result<Value> {
    ensure_render_budget(value.as_ref(), MAX_CODE_RESULT_BYTES)?;
    bounded_json(
        ValueRef(value.as_ref(), 0, Mode::Tagged),
        MAX_CODE_RESULT_BYTES,
        "Monty result",
    )
}

pub(super) fn tool_args(value: ObjectRef<'_>) -> Result<Value> {
    ensure_render_budget(value, MAX_CODE_INLINE_REQUEST_BYTES)?;
    bounded_json(
        ValueRef(value, 0, Mode::Arguments),
        MAX_CODE_INLINE_REQUEST_BYTES,
        "talon_tool arguments",
    )
}

fn ensure_render_budget(value: ObjectRef<'_>, limit: usize) -> Result<()> {
    fn fits(value: ObjectRef<'_>, depth: usize, remaining: &mut usize, limit: usize) -> bool {
        if depth > MAX_CODE_INPUT_DEPTH || *remaining == 0 {
            return false;
        }
        *remaining -= 1;
        let value_node = node(value);
        if value_node
            .decoded_size()
            .saturating_sub(std::mem::size_of::<MontyNode>())
            > limit
        {
            return false;
        }
        let mut allowed = true;
        value_node.for_each_child(|id| {
            if allowed {
                allowed = fits(child(value, id), depth + 1, remaining, limit);
            }
        });
        allowed
    }
    // Monty's Display builds a vector of repr pieces for each container before
    // writing it. Bound that work as well as the final emitted byte count.
    let mut remaining = MAX_CODE_INPUT_NODES;
    if !fits(value, 0, &mut remaining, limit) {
        return Err(anyhow!(
            "Monty value exceeds the payload, nesting, or expanded-value limit"
        ));
    }
    Ok(())
}

fn bounded_json(value: impl Serialize, limit: usize, label: &str) -> Result<Value> {
    let mut writer = BoundedByteWriter::new(limit);
    if let Err(error) = serde_json::to_writer(&mut writer, &value) {
        if writer.exceeded {
            return Err(anyhow!("{label} exceeds the {limit} byte limit"));
        }
        return Err(anyhow!("failed to serialize {label}: {error}"));
    }
    Ok(serde_json::from_slice(&writer.bytes)?)
}

#[derive(Clone, Copy)]
enum Mode {
    Tagged,
    Arguments,
}

#[derive(Clone, Copy)]
struct ValueRef<'a>(ObjectRef<'a>, usize, Mode);

impl<'a> ValueRef<'a> {
    fn child(self, id: NodeId) -> Self {
        Self(child(self.0, id), self.1 + 1, self.2)
    }

    fn tagged<S: Serializer>(self, serializer: S) -> Result<S::Ok, S::Error> {
        let items = |ids| Items(self, ids);
        match node(self.0) {
            MontyNode::List(ids) => {
                serializer.serialize_newtype_variant("MontyObject", 0, "List", &items(ids))
            }
            MontyNode::Tuple(ids) => {
                serializer.serialize_newtype_variant("MontyObject", 0, "Tuple", &items(ids))
            }
            MontyNode::Set(ids) => {
                serializer.serialize_newtype_variant("MontyObject", 0, "Set", &items(ids))
            }
            MontyNode::FrozenSet(ids) => {
                serializer.serialize_newtype_variant("MontyObject", 0, "FrozenSet", &items(ids))
            }
            MontyNode::Dict(pairs) => {
                serializer.serialize_newtype_variant("MontyObject", 0, "Dict", &Pairs(self, pairs))
            }
            MontyNode::NamedTuple {
                type_name,
                field_names,
                values,
            } => {
                #[derive(Serialize)]
                struct NamedTuple<'a> {
                    type_name: &'a str,
                    field_names: &'a [String],
                    values: Items<'a>,
                }
                serializer.serialize_newtype_variant(
                    "MontyObject",
                    0,
                    "NamedTuple",
                    &NamedTuple {
                        type_name,
                        field_names,
                        values: items(values),
                    },
                )
            }
            MontyNode::Function {
                name,
                docstring,
                is_async: false,
            } => {
                #[derive(Serialize)]
                struct Function<'a> {
                    name: &'a str,
                    docstring: &'a Option<String>,
                }
                serializer.serialize_newtype_variant(
                    "MontyObject",
                    0,
                    "Function",
                    &Function { name, docstring },
                )
            }
            // Class/module values now carry shared definitions and identities.
            // Keep their readable representation without leaking arena indices.
            MontyNode::ClassType(_)
            | MontyNode::ClassInstance { .. }
            | MontyNode::Module { .. } => {
                let repr = bounded_monty_display(&self.0).map_err(S::Error::custom)?;
                serializer.serialize_newtype_variant("MontyObject", 0, "Repr", &repr)
            }
            leaf => leaf.serialize(serializer),
        }
    }

    fn arguments<S: Serializer>(self, serializer: S) -> Result<S::Ok, S::Error> {
        match node(self.0) {
            MontyNode::None => serializer.serialize_none(),
            MontyNode::Bool(value) => serializer.serialize_bool(*value),
            MontyNode::Int(value) => serializer.serialize_i64(*value),
            MontyNode::Float(value) if value.is_finite() => serializer.serialize_f64(*value),
            MontyNode::Float(_) => Err(S::Error::custom(
                "non-finite float not supported in talon_tool args",
            )),
            MontyNode::String(value) => serializer.serialize_str(value),
            MontyNode::Bytes(value) => {
                // Reject before allocating the encoded copy, then let the
                // bounded writer account for the enclosing JSON as well.
                if value.len() > MAX_CODE_INLINE_REQUEST_BYTES / 4 * 3 {
                    return Err(S::Error::custom(
                        "talon_tool byte argument exceeds the size limit",
                    ));
                }
                let encoded = general_purpose::STANDARD.encode(value);
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("content_base64", &encoded)?;
                map.end()
            }
            MontyNode::List(ids) | MontyNode::Tuple(ids) | MontyNode::Set(ids) => {
                Items(self, ids).serialize(serializer)
            }
            MontyNode::Dict(pairs) => {
                let mut map = serializer.serialize_map(Some(pairs.len()))?;
                for (key, value) in pairs {
                    let key = child(self.0, *key);
                    let value = self.child(*value);
                    if let Some(key) = key.as_str() {
                        map.serialize_entry(key, &value)?;
                    } else {
                        let key = bounded_monty_display(&key).map_err(S::Error::custom)?;
                        map.serialize_entry(&key, &value)?;
                    }
                }
                map.end()
            }
            _ => Err(S::Error::custom(format!(
                "cannot pass {} value from Python to Talon tool",
                self.0.type_name()
            ))),
        }
    }
}

impl Serialize for ValueRef<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.1 > MAX_CODE_INPUT_DEPTH {
            return Err(S::Error::custom(
                "Monty value exceeds the maximum nesting depth",
            ));
        }
        match self.2 {
            Mode::Tagged => self.tagged(serializer),
            Mode::Arguments => self.arguments(serializer),
        }
    }
}

struct Items<'a>(ValueRef<'a>, &'a [NodeId]);

impl Serialize for Items<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut sequence = serializer.serialize_seq(Some(self.1.len()))?;
        for id in self.1 {
            sequence.serialize_element(&self.0.child(*id))?;
        }
        sequence.end()
    }
}

struct Pairs<'a>(ValueRef<'a>, &'a [(NodeId, NodeId)]);

impl Serialize for Pairs<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut sequence = serializer.serialize_seq(Some(self.1.len()))?;
        for (key, value) in self.1 {
            sequence.serialize_element(&(self.0.child(*key), self.0.child(*value)))?;
        }
        sequence.end()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn results_preserve_tagged_nested_values() {
        let value = MontyObject::dict([(
            MontyObject::string("items"),
            MontyObject::list([
                MontyObject::int(1),
                MontyObject::none(),
                MontyObject::bool(true),
            ]),
        )]);
        assert_eq!(
            result(&value).unwrap(),
            json!({"Dict": [[{"String": "items"}, {"List": [{"Int": 1}, "None", {"Bool": true}]}]]})
        );
    }

    #[test]
    fn tool_arguments_convert_collections_keys_and_bytes() {
        let value = MontyObject::dict([
            (
                MontyObject::string("items"),
                MontyObject::tuple([MontyObject::float(2.5), MontyObject::bool(true)]),
            ),
            (MontyObject::int(7), MontyObject::bytes([0, 255])),
        ]);
        assert_eq!(
            tool_args(value.as_ref()).unwrap(),
            json!({"items": [2.5, true], "7": {"content_base64": "AP8="}})
        );
    }

    #[test]
    fn shared_subtrees_cannot_expand_past_json_budgets() {
        use monty_types::unstable::{object_from_graph, MontyGraph};
        let mut graph = MontyGraph::new();
        let text = graph.push(MontyNode::String("x".repeat(1024)));
        let inner = graph.push(MontyNode::List(vec![text; 1024]));
        let outer = graph.push(MontyNode::List(vec![inner; 1024]));
        let bytes = object_from_graph(graph.clone(), inner).unwrap();
        assert!(result(&bytes).is_err());
        assert!(tool_args(bytes.as_ref()).is_err());
        let value = object_from_graph(graph, outer).unwrap();
        // The arena is small, but fully expanding it would exceed one GiB.
        assert!(result(&value).is_err());
        assert!(tool_args(value.as_ref()).is_err());
    }
}
