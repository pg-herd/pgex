//! Check aliases before deserialization loses their origins or formats a secret as an error.
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
};

use anyhow::{Result, anyhow, bail, ensure};
use serde_saphyr::granit_parser::{Event, Marker, Parser, ScalarStyle};

pub(super) fn validate(text: &str) -> Result<()> {
    if !text.contains('&') || !text.contains('*') {
        return Ok(());
    }
    let nodes = read_nodes(text)?;
    if nodes.is_empty() {
        return Ok(());
    }

    let mut secrets = Vec::new();
    let mut public_uses = HashMap::new();
    let mut visited = HashSet::new();
    let mut pending = vec![(0, Field::Root, None::<Marker>)];
    while let Some((id, field, alias)) = pending.pop() {
        // Sharing an anchored block must not multiply the work by its number of uses.
        if !visited.insert((id, field, alias.is_some())) {
            continue;
        }
        match (field, alias) {
            (Field::Secret(name), None) => secrets.push((id, name)),
            (Field::Secret(_), Some(_)) | (_, None) => {}
            (_, Some(at)) => {
                public_uses.entry(id).or_insert(at);
            }
        }
        match &nodes[id] {
            Node::Alias(target, at) => pending.push((*target, field, Some(alias.unwrap_or(*at)))),
            Node::Map(entries) => {
                for &[key, value] in entries.as_chunks::<2>().0 {
                    // A mapping key is public, including a table name with inline settings.
                    pending.push((key, Field::Public, alias));
                    let literal_key = match nodes[key] {
                        Node::Alias(to, _) => to,
                        _ => key,
                    };
                    let child = match &nodes[literal_key] {
                        Node::MergeKey => field,
                        Node::Scalar(name) => field.child(name),
                        _ => Field::Public,
                    };
                    pending.push((value, child, alias));
                }
            }
            Node::Sequence(items) => {
                // A YAML merge may use a sequence of mappings at the enclosing field.
                for &item in items {
                    pending.push((item, field, alias));
                }
            }
            Node::MergeKey | Node::Scalar(_) => {}
        }
    }

    for (id, secret) in secrets {
        if let Some(at) = public_uses.get(&id) {
            bail!(
                "An alias to {secret} can only be used in a secret field (line {}, column {})",
                at.line(),
                at.col() + 1
            );
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum Field {
    Root,
    Endpoint(&'static str),
    Connection(&'static str),
    Secret(&'static str),
    Public,
}

impl Field {
    fn child(self, key: &str) -> Self {
        match (self, key) {
            (Self::Root, "source") => Self::Endpoint("source"),
            (Self::Root, "target") => Self::Endpoint("target"),
            (Self::Endpoint(side), "connection") => Self::Connection(side),
            (Self::Connection("source"), "password") => Self::Secret("source.connection.password"),
            (Self::Connection("source"), "url") => Self::Secret("source.connection.url"),
            (Self::Connection("target"), "password") => Self::Secret("target.connection.password"),
            (Self::Connection("target"), "url") => Self::Secret("target.connection.url"),
            _ => Self::Public,
        }
    }
}

// Use the same YAML parser as serde-saphyr. Its events already resolve each alias to
// the correct anchor ID, including anchor redefinitions. Keep references unexpanded.
enum Node<'a> {
    Scalar(Cow<'a, str>),
    MergeKey,
    Map(Vec<usize>),
    Sequence(Vec<usize>),
    Alias(usize, Marker),
}

fn read_nodes(text: &str) -> Result<Vec<Node<'_>>> {
    let mut nodes = Vec::new();
    let mut parents = Vec::<usize>::new();
    let mut anchors = HashMap::new();
    let max_nodes = serde_saphyr::Budget::default().max_events;
    for item in Parser::new_from_str(text) {
        let (event, span) = item.map_err(|err| {
            let at = err.marker();
            anyhow!(
                "Invalid YAML at line {}, column {}",
                at.line(),
                at.col() + 1
            )
        })?;
        let (node, anchor) = match event {
            Event::Scalar(value, style, anchor, tag) => {
                let merge = value == "<<"
                    && tag.as_deref().map_or(style == ScalarStyle::Plain, |tag| {
                        tag.handle() == "tag:yaml.org,2002:" && tag.suffix() == "merge"
                    });
                (
                    if merge {
                        Node::MergeKey
                    } else {
                        Node::Scalar(value)
                    },
                    anchor,
                )
            }
            Event::Alias(anchor) => (Node::Alias(anchors[&anchor], span.start), 0),
            Event::MappingStart(_, anchor, _) => (Node::Map(Vec::new()), anchor),
            Event::SequenceStart(_, anchor, _) => (Node::Sequence(Vec::new()), anchor),
            Event::MappingEnd | Event::SequenceEnd => {
                parents.pop();
                continue;
            }
            Event::DocumentStart(..) if !nodes.is_empty() => bail!("Expected one YAML document"),
            _ => continue,
        };
        let id = nodes.len();
        ensure!(
            id < max_nodes,
            "YAML configuration exceeds the parser event limit"
        );
        if anchor != 0 {
            anchors.insert(anchor, id);
        }
        if let Some(&parent) = parents.last() {
            match &mut nodes[parent] {
                Node::Map(children) | Node::Sequence(children) => children.push(id),
                _ => unreachable!("only containers are pushed onto the parent stack"),
            }
        }
        if matches!(node, Node::Map(_) | Node::Sequence(_)) {
            parents.push(id);
        }
        nodes.push(node);
    }
    Ok(nodes)
}
