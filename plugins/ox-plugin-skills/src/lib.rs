//! Out-of-process `SKILL.md` discovery, loading, inline triggers, and compaction preservation
//! plugin for `oxide-code`.

mod compaction;
mod config;
mod inline;
mod registry;
mod server;

pub use self::registry::{SKILL_FILENAME, SkillActivation, SkillRegistry};
pub use self::server::serve;
