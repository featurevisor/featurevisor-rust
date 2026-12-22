//! What is worked out from the nodes of the schemas, kept with the nodes it is about.

use crate::engine::{Kinds, Validator};
use crate::store::Edition;
use crate::values::{self, Print};
use crate::variants::Variants;
use serde_json::Value;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

/// A node made from another, such as one with its mutations applied, with its validator once a
/// value is judged by it.
pub(crate) struct Made {
    pub node: Arc<Value>,
    validator: OnceLock<Validator>,
}

impl Made {
    pub(crate) fn of(node: Arc<Value>) -> Self {
        Self {
            node,
            validator: OnceLock::new(),
        }
    }

    pub(crate) fn validator(&self, edition: &Edition) -> &Validator {
        if let Some(validate) = self.validator.get() {
            return validate;
        }
        // Compiled before the slot is taken, since a schema can lead back to itself.
        let validate = edition.validator(&self.node);
        self.validator.get_or_init(|| validate)
    }
}

/// What applying the mutations an id names to a node gives: its rules, or why they cannot be read.
pub(crate) type Applied = Result<Arc<Made>, Arc<str>>;

/// What was worked out from a node, each part once something asks for it. Nodes that hold the same
/// share it, so what a mutation leaves as it was is not worked out again under its other rules.
#[derive(Default)]
pub(crate) struct Kept {
    /// A fingerprint of what the node holds, which stands for the node.
    pub print: u128,
    /// The node on its own, for what goes on holding it without the node it is in.
    pub alone: OnceLock<Arc<Value>>,
    pub validator: OnceLock<Validator>,
    /// The variants of a `oneOf`, or none for one that has none.
    pub variants: OnceLock<Option<Arc<Variants>>>,
    /// Which branch of a `oneOf` takes each kind of value, or none where one cannot say.
    pub kinds: OnceLock<Option<Arc<Kinds>>>,
    /// The constants of a `oneOf` that is a list of them, or none for any other.
    pub constants: OnceLock<Option<Arc<Vec<Value>>>>,
    /// The schema a reference leads to, where mutations around the reference change it.
    pub used: OnceLock<Option<Arc<Value>>>,
    /// The fields the conditions of its mutations read.
    pub inputs: OnceLock<Arc<Vec<String>>>,
    /// The node with its mutations applied, by which of them matched.
    pub applied: Mutex<HashMap<String, Applied>>,
}

/// One part of what is kept of a node, worked out the first time, or every time for a node nothing
/// is kept of. It is worked out before the slot is taken, since a schema can lead back to itself.
pub(crate) fn once<T: Clone>(
    kept: Option<&Kept>,
    slot: fn(&Kept) -> &OnceLock<T>,
    work: impl FnOnce() -> T,
) -> T {
    let Some(kept) = kept else {
        return work();
    };
    if let Some(found) = slot(kept).get() {
        return found.clone();
    }
    let found = work();
    slot(kept).get_or_init(|| found).clone()
}

/// An address is spread by one multiplication, since a sender cannot choose it.
#[derive(Default)]
struct PlaceHasher(u64);

impl Hasher for PlaceHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.write_usize(usize::from(*byte));
        }
    }

    fn write_usize(&mut self, place: usize) {
        let mixed = (self.0 ^ place as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        self.0 = mixed ^ (mixed >> 32);
    }
}

#[derive(Default)]
struct Held {
    /// By the address of each node inside the values held, which neither move nor go while they are.
    places: HashMap<usize, Arc<Kept>, BuildHasherDefault<PlaceHasher>>,
    /// By what each node holds.
    contents: HashMap<u128, Arc<Kept>>,
    values: Vec<Arc<Value>>,
}

/// The nodes of the schemas of one edition, and those made from them. A node is known by its
/// address, so finding what is kept of one costs a lookup however much it holds. An address is
/// only ever one of a value held here, which nothing else can have while it is, so a node from
/// anywhere else is not known, and what is asked of it is worked out for that once.
#[derive(Default)]
pub(crate) struct Nodes(RwLock<Held>);

fn place_of(node: &Value) -> usize {
    node as *const Value as usize
}

impl Nodes {
    pub(crate) fn kept(&self, node: &Value) -> Option<Arc<Kept>> {
        self.0
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .places
            .get(&place_of(node))
            .cloned()
    }

    /// How many values are held, and how many different nodes are inside them.
    #[cfg(test)]
    pub(crate) fn len(&self) -> (usize, usize) {
        let held = self.0.read().unwrap_or_else(|error| error.into_inner());
        (held.values.len(), held.contents.len())
    }

    /// Holds a node, so it and each node inside it are known from now on.
    pub(crate) fn hold(&self, node: &Arc<Value>) -> Arc<Kept> {
        let mut held = self.0.write().unwrap_or_else(|error| error.into_inner());
        if let Some(kept) = held.places.get(&place_of(node)) {
            return Arc::clone(kept);
        }
        held.values.push(Arc::clone(node));
        held.place(node);
        let kept = Arc::clone(&held.places[&place_of(node)]);
        kept.alone.get_or_init(|| Arc::clone(node));
        kept
    }
}

impl Held {
    /// Makes a node and each inside it known, and gives a fingerprint of what it holds, made of
    /// those of the nodes inside it, so each is read once however deep it is.
    fn place(&mut self, node: &Value) -> u128 {
        let mut print = Print::ordered();
        let entries = node.as_object();
        print.nodes(entries.map_or(0, |entries| entries.len()));
        for (key, value) in entries.into_iter().flatten() {
            print.text(key);
            match (key.as_str(), value) {
                ("properties", Value::Object(fields)) => {
                    print.nodes(fields.len());
                    for (name, field) in fields {
                        print.text(name);
                        print.print(self.inside(field));
                    }
                }
                ("items" | "additionalProperties", Value::Object(_)) => {
                    print.nodes(1);
                    print.print(self.inside(value));
                }
                ("oneOf", Value::Array(branches)) => {
                    print.nodes(branches.len());
                    for branch in branches {
                        print.print(self.inside(branch));
                    }
                }
                _ => print.value(value),
            }
        }
        let print = print.finish();
        let kept = self.contents.entry(print).or_insert_with(|| {
            Arc::new(Kept {
                print,
                ..Kept::default()
            })
        });
        self.places.insert(place_of(node), Arc::clone(kept));
        print
    }

    fn inside(&mut self, node: &Value) -> u128 {
        if node.is_object() {
            values::deeper(|| self.place(node))
        } else {
            values::fingerprint(node)
        }
    }
}
