//! Out-of-process `SKILL.md` discovery, loading, inline triggers, and compaction preservation
//! plugin for `oxide-code`.

mod compaction;
mod config;
mod frontmatter;
mod inline;
mod registry;
mod server;

pub use self::compaction::{
    MAX_PRESERVED_SKILLS_CHARS, format_preserved_skills_block,
    format_preserved_skills_block_with_budget,
};
pub use self::config::{DEFAULT_INLINE_TRIGGER, SkillsConfig};
pub use self::frontmatter::{Frontmatter, FrontmatterError};
pub use self::inline::collect_inline_skill_blocks;
pub use self::registry::{
    LOAD_SKILL_TOOL_NAME, SKILL_FILENAME, Skill, SkillActivation, SkillDiscovery, SkillError,
    SkillMatchMode, SkillRegistry, collect_skill_roots, format_skill_block, format_skill_prompt,
    skill_tag, tag_matches_skill,
};
pub use self::server::serve;
