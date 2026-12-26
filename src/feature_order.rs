//! The order to install Features in, ported from upstream's `containerFeaturesOrder.ts`.

use crate::error::{Error, Result};
use crate::features::{FeatureSet, Resolver, Source, UserFeature};
use crate::js::{locale_compare, stringify, to_js_string, truthy, Obj};
use crate::log::{Level, Log};
use crate::oci::sha256;
use serde_json::{json, Value};
use std::cmp::Ordering;
use std::collections::VecDeque;

struct Node {
    user_provided: bool,
    id: String,
    options: Value,
    set: FeatureSet,
    /// Indices of nodes.
    depends_on: Vec<usize>,
    installs_after: Vec<usize>,
    /// The current and previous names.
    aliases: Option<Vec<Value>>,
    priority: usize,
}

/// The Features with their dependencies.
#[derive(Default)]
pub struct Graph {
    nodes: Vec<Node>,
    /// The nodes to install, without duplicates.
    worklist: Vec<usize>,
}

/// Before it was looked up.
struct Pending {
    user_provided: bool,
    feature: UserFeature,
    /// The node that depends on it.
    parent: Option<usize>,
}

fn string(value: &Value) -> Option<&str> {
    value.as_str()
}

fn aliases(metadata: &Obj) -> Vec<Value> {
    let get = |key: &str| metadata.get(key).filter(|v| truthy(v)).cloned();
    let current = get("currentId").or_else(|| get("id")).unwrap_or_default();
    let mut aliases = vec![current];
    if let Some(Value::Array(legacy)) = get("legacyIds") {
        aliases.extend(legacy);
    }
    aliases
}

impl Graph {
    pub fn build(
        resolver: &Resolver,
        features: &[UserFeature],
        override_order: Option<&Value>,
    ) -> Result<Self> {
        let mut graph = Graph::default();
        let mut pending: VecDeque<_> = features
            .iter()
            .map(|f| Pending {
                user_provided: true,
                feature: f.clone(),
                parent: None,
            })
            .collect();
        while let Some(next) = pending.pop_front() {
            graph.add(resolver, next, &mut pending)?;
        }
        if let Some(Value::Array(order)) = override_order {
            graph.apply_override(resolver, order)?;
        }
        Ok(graph)
    }

    fn add(
        &mut self,
        resolver: &Resolver,
        Pending {
            user_provided,
            feature: UserFeature { mut id, options },
            parent,
        }: Pending,
        pending: &mut VecDeque<Pending>,
    ) -> Result<()> {
        let text = format!("Resolving Feature dependencies for '{id}'...");
        resolver.log().write(&text, Level::Info);
        let set = resolver.process(&mut id, &options)?.ok_or_else(|| {
            Error::new(format!("ERR: Feature '{id}' could not be processed.  You may not have permission to access this Feature, or may not be logged in.  If the issue persists, report this to the Feature author."))
        })?;
        let index = self.nodes.len();
        self.nodes.push(Node {
            user_provided,
            id,
            options,
            set,
            depends_on: Vec::new(),
            installs_after: Vec::new(),
            aliases: None,
            priority: 0,
        });
        if let Some(parent) = parent {
            self.nodes[parent].depends_on.push(index);
        }
        // This also ends cycles, which are reported later.
        if self.worklist.iter().any(|&other| self.equal(other, index)) {
            return Ok(());
        }
        self.worklist.push(index);
        let Some(metadata) = resolver.metadata(&self.nodes[index].set)? else {
            return Ok(());
        };
        self.nodes[index].aliases = Some(aliases(&metadata));
        if let Some(Value::Object(depends_on)) = metadata.get("dependsOn") {
            pending.extend(depends_on.iter().map(|(id, options)| Pending {
                user_provided: false,
                feature: UserFeature {
                    id: id.clone(),
                    options: options.clone(),
                },
                parent: Some(index),
            }));
        }
        if let Some(Value::Array(after)) = metadata.get("installsAfter") {
            for id in after {
                let dependency = self.soft_dependency(resolver, &to_js_string(id), index)?;
                self.nodes[index].installs_after.push(dependency);
            }
        }
        self.nodes[index].set.feature.extend(metadata);
        Ok(())
    }

    /// Adds a Feature that is not necessarily installed.
    fn soft_dependency(&mut self, resolver: &Resolver, id: &str, of: usize) -> Result<usize> {
        let (mut new_id, options) = (id.to_owned(), json!({}));
        let set = resolver.process(&mut new_id, &options)?.ok_or_else(|| {
            let of = &self.nodes[of].id;
            Error::new(format!(
                "installsAfter dependency '{new_id}' of Feature '{of}' could not be processed."
            ))
        })?;
        let metadata = match set.source {
            Source::Oci { .. } => resolver.metadata(&set)?,
            _ => None,
        };
        self.nodes.push(Node {
            user_provided: false,
            id: new_id,
            options,
            set,
            depends_on: Vec::new(),
            installs_after: Vec::new(),
            aliases: metadata.as_ref().map(aliases),
            priority: 0,
        });
        Ok(self.nodes.len() - 1)
    }

    /// Increases the priority of the Features in `overrideFeatureInstallOrder`.
    fn apply_override(&mut self, resolver: &Resolver, order: &[Value]) -> Result<()> {
        for (i, id) in order.iter().enumerate().rev() {
            let priority = order.len() - i;
            let mut id = to_js_string(id);
            let options = json!({});
            let set = resolver.process(&mut id, &options)?.ok_or_else(|| {
                Error::new(format!(
                    "Feature '{id}' in 'overrideFeatureInstallOrder' could not be processed."
                ))
            })?;
            for &index in &self.worklist {
                if self.nodes[index].satisfies(&set, None) {
                    let node = &mut self.nodes[index];
                    let text = format!(
                        "[override]: '{}' has override priority of {priority}",
                        node.id
                    );
                    resolver.log().write(&text, Level::Trace);
                    node.priority = node.priority.max(priority);
                }
            }
        }
        Ok(())
    }

    fn equal(&self, a: usize, b: usize) -> bool {
        let (a, b) = (&self.nodes[a], &self.nodes[b]);
        std::mem::discriminant(&a.set.source) == std::mem::discriminant(&b.set.source)
            && a.compare(b).is_eq()
    }

    fn satisfies(&self, node: usize, dependency: usize) -> bool {
        let dependency = &self.nodes[dependency];
        self.nodes[node].satisfies(&dependency.set, dependency.aliases.as_deref())
    }

    fn names(&self, nodes: &[usize]) -> String {
        let names: Vec<_> = nodes.iter().map(|&n| self.nodes[n].id.as_str()).collect();
        names.join(", ")
    }

    /// The node as upstream has it in memory, whose hash is part of the diagram.
    fn to_json(&self, index: usize) -> Value {
        let node = &self.nodes[index];
        let list = |nodes: &[usize]| nodes.iter().map(|&n| self.to_json(n)).collect::<Vec<_>>();
        let kind = if node.user_provided {
            "user-provided"
        } else {
            "resolved"
        };
        let mut result = Obj::new();
        result.insert("type".into(), kind.into());
        result.insert("userFeatureId".into(), node.id.clone().into());
        result.insert("options".into(), node.options.clone());
        if !node.user_provided {
            result.insert("featureSet".into(), node.set.to_json());
        }
        result.insert("dependsOn".into(), list(&node.depends_on).into());
        result.insert("installsAfter".into(), list(&node.installs_after).into());
        result.insert("roundPriority".into(), node.priority.into());
        if node.user_provided {
            result.insert("featureSet".into(), node.set.to_json());
        }
        if let Some(aliases) = &node.aliases {
            result.insert("featureIdAliases".into(), aliases.clone().into());
        }
        result.into()
    }

    /// A flowchart for https://mermaid.live.
    pub fn diagram(&self) -> String {
        let mut lines = String::from("flowchart\n");
        for &root in &self.worklist {
            if self.nodes[root].user_provided {
                lines.push_str(&self.diagram_node(root));
                lines.push('\n');
                self.diagram_edges(root, &mut lines);
            }
        }
        lines
    }

    fn diagram_node(&self, index: usize) -> String {
        let node = &self.nodes[index];
        let digest = sha256(stringify(&self.to_json(index)).as_bytes());
        let hash = &digest["sha256:".len()..][..6];
        let name = |v: &Value| match v {
            Value::Null => String::new(),
            v => to_js_string(v),
        };
        let aliases = node.aliases.iter().flatten().map(name).collect::<Vec<_>>();
        let aliases = if node.aliases.is_some() {
            format!("<br>aliases: {}", aliases.join(", "))
        } else {
            String::new()
        };
        format!("{hash}[{}<br/><{}>{aliases}]", node.id, node.priority)
    }

    fn diagram_edges(&self, index: usize, lines: &mut String) {
        let node = &self.nodes[index];
        let mut add = |arrow: &str, dependency: usize, matches: &dyn Fn(usize) -> bool| {
            for &other in self.worklist.iter().filter(|w| matches(**w)) {
                let (from, to) = (self.diagram_node(index), self.diagram_node(other));
                lines.push_str(&format!("{from} {arrow} {to}\n"));
            }
            self.diagram_edges(dependency, lines);
        };
        for &d in &node.depends_on {
            add("-->", d, &|w| self.equal(w, d));
        }
        for &d in &node.installs_after {
            add("-.->", d, &|w| self.satisfies(w, d));
        }
    }
}

impl Node {
    /// Whether this is the Feature another one wants to be installed after.
    fn satisfies(&self, other: &FeatureSet, aliases: Option<&[Value]>) -> bool {
        match (&self.set.source, &other.source) {
            (Source::Oci { reference: a, .. }, Source::Oci { reference: b, .. }) => {
                let prefix = format!("{}/{}/", b.registry, b.namespace);
                let is_alias =
                    |id: &Value| a.resource.strip_prefix(&prefix) == Some(&to_js_string(id));
                a.resource == b.resource || aliases.into_iter().flatten().any(is_alias)
            }
            (Source::File { path: a }, Source::File { path: b }) => a == b,
            (Source::Tarball { uri: a }, Source::Tarball { uri: b }) => a == b,
            (Source::GitHub { .. }, Source::GitHub { .. }) => {
                self.set.user_id_without_version() == other.user_id_without_version()
            }
            _ => false,
        }
    }

    fn compare(&self, other: &Self) -> Ordering {
        let by_options = || compare_options(&self.options, &other.options);
        match (&self.set.source, &other.set.source) {
            (
                Source::Oci {
                    reference: a,
                    manifest: am,
                },
                Source::Oci {
                    reference: b,
                    manifest: bm,
                },
            ) => {
                if am.digest == bm.digest && by_options().is_eq() {
                    return Ordering::Equal;
                }
                let prefixes = [a, b].map(|r| format!("{}/{}", r.registry, r.namespace));
                if prefixes[0] != prefixes[1] {
                    return locale_compare(&prefixes[0], &prefixes[1]);
                }
                let ids = |node: &Self, id: &str| {
                    let own = || vec![Value::from(id)];
                    node.aliases.clone().unwrap_or_else(own)
                };
                let (a_ids, b_ids) = (ids(self, &a.id), ids(other, &b.id));
                let is_common =
                    |id: &Value| string(id).is_some_and(|i| !i.is_empty()) && b_ids.contains(id);
                if !a_ids.iter().any(is_common) {
                    let by_id = locale_compare(&a.id, &b.id);
                    if by_id.is_ne() {
                        return by_id;
                    }
                }
                if let (Some(a), Some(b)) = (&a.tag, &b.tag) {
                    if a != b && !a.is_empty() && !b.is_empty() {
                        return locale_compare(a, b);
                    }
                }
                by_options().then_with(|| locale_compare(&am.digest, &bm.digest))
            }
            (Source::File { path: a }, Source::File { path: b }) => {
                locale_compare(a, b).then_with(by_options)
            }
            (Source::Tarball { uri: a }, Source::Tarball { uri: b }) => {
                locale_compare(a, b).then_with(by_options)
            }
            (Source::GitHub { .. }, Source::GitHub { .. }) => {
                let (a, b) = (&self.set, &other.set);
                locale_compare(a.user_id_without_version(), b.user_id_without_version())
                    .then_with(by_options)
            }
            _ => locale_compare(&self.set.user_id, &other.set.user_id),
        }
    }
}

fn compare_options(a: &Value, b: &Value) -> Ordering {
    let type_name = |v: &Value| match v {
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        _ => "object",
    };
    match (a, b) {
        (Value::String(a), Value::String(b)) => locale_compare(a, b),
        (Value::Bool(a), Value::Bool(b)) => a.cmp(b),
        (Value::Object(a), Value::Object(b)) => {
            if a.len() != b.len() {
                return a.len().cmp(&b.len());
            }
            let sorted = |o: &Obj| {
                let mut entries: Vec<_> = o.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                entries.sort_by(|a, b| a.0.cmp(&b.0));
                entries
            };
            for ((a_key, a), (b_key, b)) in sorted(a).iter().zip(&sorted(b)) {
                let by_value = || match (a, b) {
                    (Value::String(a), Value::String(b)) => locale_compare(a, b),
                    (Value::Bool(a), Value::Bool(b)) => a.cmp(b),
                    _ => Ordering::Equal,
                };
                let order = if a_key == b_key {
                    by_value()
                } else {
                    return locale_compare(a_key, b_key);
                };
                if order.is_ne() {
                    return order;
                }
            }
            Ordering::Equal
        }
        _ => type_name(a).cmp(type_name(b)),
    }
}

/// Sorts like JavaScript for short lists. The comparison is not always consistent, which the
/// standard library does not accept.
fn sort(list: &mut Vec<usize>, compare: impl Fn(usize, usize) -> Ordering) {
    for i in 1..list.len() {
        let item = list.remove(i);
        let (mut left, mut right) = (0, i);
        while left < right {
            let middle = left + (right - left) / 2;
            if compare(item, list[middle]).is_lt() {
                right = middle;
            } else {
                left = middle + 1;
            }
        }
        list.insert(left, item);
    }
}

/// The Features in the order to install them, or `None` if they can't be ordered.
pub fn installation_order(graph: &mut Graph, log: &Log) -> Result<Option<Vec<FeatureSet>>> {
    if graph.worklist.is_empty() {
        log.error("Zero length or undefined worklist.");
        return Ok(None);
    }
    // Ignore the ones that aren't installed.
    for index in graph.worklist.clone() {
        let after = std::mem::take(&mut graph.nodes[index].installs_after);
        let is_installed = |d: &usize| graph.worklist.iter().any(|&n| graph.satisfies(n, *d));
        let (after, ignored): (Vec<_>, Vec<_>) = after.into_iter().partition(is_installed);
        for &dependency in ignored.iter().rev() {
            let id = &graph.nodes[dependency].id;
            let text = format!(
                "Soft-dependency '{id}' is not required.  Removing from installation order..."
            );
            log.write(&text, Level::Info);
        }
        graph.nodes[index].installs_after = after;
    }

    let mut worklist = graph.worklist.clone();
    let mut order: Vec<usize> = Vec::new();
    while !worklist.is_empty() {
        let is_ready = |&index: &usize| {
            let node = &graph.nodes[index];
            let installed = |d: &usize| order.iter().any(|&i| graph.equal(i, *d));
            let after = |d: &usize| order.iter().any(|&i| graph.satisfies(i, *d));
            node.depends_on.iter().all(installed) && node.installs_after.iter().all(after)
        };
        let mut round: Vec<_> = worklist.iter().copied().filter(is_ready).collect();
        if round.is_empty() {
            log.error("Circular dependency detected!");
            log.error(&format!("Nodes remaining: {}", graph.names(&worklist)));
            return Ok(None);
        }
        let priority = |index: usize| graph.nodes[index].priority;
        let highest = round.iter().map(|&i| priority(i)).max();
        round.retain(|&i| Some(priority(i)) == highest);
        worklist.retain(|&w| !round.iter().any(|&r| graph.equal(r, w)));
        sort(&mut round, |a, b| graph.nodes[a].compare(&graph.nodes[b]));
        log.write(&format!("[round] {}", graph.names(&round)), Level::Trace);
        order.extend(round);
    }
    let sets = order.into_iter().map(|i| graph.nodes[i].set.clone());
    Ok(Some(sets.collect()))
}
