#![forbid(unsafe_code)]

//! AI access to Inventia.
//!
//! - [`tools`]: the CAD tools an agent works with, over the local node's wire protocol. Used by
//!   `inventia-mcp` and by the chat; the node checks every request itself.
//! - `chat` (feature `chat`): a conversation with a model the user connects ([`provider`]),
//!   which calls the same tools. Keys are kept in the system's credential store ([`keys`]).

pub mod tools;

#[cfg(feature = "chat")]
pub mod chat;
#[cfg(feature = "chat")]
mod http;
#[cfg(feature = "chat")]
pub mod keys;
#[cfg(feature = "chat")]
pub mod provider;
#[cfg(feature = "chat")]
pub mod sign_in;
#[cfg(feature = "chat")]
mod wire;

/// How to work with the tools: the start of every agent's instructions.
pub const GUIDE: &str = "A part is made of features: add_sketch draws closed shapes, upsert_feature extrudes or revolves them \
and adds fillets and chamfers. Put edits that belong together into one batch: it is faster and one undo step, and later \
steps use what earlier ones made. Refer to faces and edges by what they are with {\"find\": {...}} instead of listing \
them first. Every edit answers with 'changes': check 'ok', 'warning' and the sizes, and look at the result with view. \
Answers are short; ask for detail only when you need it. When an edit went wrong, undo it instead of piling on fixes. \
Name features and parts for what they are, and use set_variables for sizes a person may want to \
change. Before you call a design finished, use check_overlaps. add_script makes shapes from Python code (gears, threads, \
patterns from formulas); read script_api before writing one. The person may be watching and editing the same document: do \
not touch what you were not asked to change. Lengths are mm, +Z is up, *_deg fields are degrees.";
