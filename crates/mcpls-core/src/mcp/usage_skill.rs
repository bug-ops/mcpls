//! The tool-usage skill served over the MCP Skills extension (SEP-2640).
//!
//! The text is embedded in the binary and rendered once per server, so every
//! tool is spelled as `tools/list` spells it under the configured prefix and
//! tool selection.

use rmcp::model::{Resource, Skill, SkillFrontmatter, SkillResource, SkillResources};

use super::tool_support::{McpTool, prefixed_tool_name};
use crate::config::McpConfig;

/// URI of the skill's only file.
pub(super) const SKILL_URI: &str = "skill://mcpls-tool-usage/SKILL.md";

/// MIME type of [`SKILL_URI`].
pub(super) const SKILL_MIME_TYPE: &str = "text/markdown";

const SKILL_NAME: &str = "mcpls-tool-usage";

// Written into YAML frontmatter unquoted, so it must not contain `: `.
const SKILL_DESCRIPTION: &str = "How to combine the mcpls code intelligence tools, covering \
     positions, name addressing, incomplete results, diagnostics and applying edits.";

/// Spells every tool as a `{{name}}` placeholder.
const BODY: &str = include_str!("skill.md");

/// The skill as rendered for one server configuration.
#[derive(Debug)]
pub(super) struct UsageSkill {
    text: String,
    skill: Skill,
}

impl UsageSkill {
    /// Renders the skill for the tool names and selection of `mcp`.
    pub(super) fn render(mcp: &McpConfig) -> Self {
        let mut body = BODY.to_owned();
        let mut disabled = Vec::new();
        for tool in McpTool::ALL {
            let name = prefixed_tool_name(mcp.tool_prefix.as_ref(), tool.name());
            body = body.replace(&format!("{{{{{}}}}}", tool.name()), &name);
            if !mcp.exposes(tool) {
                disabled.push(format!("`{name}`"));
            }
        }
        if !disabled.is_empty() {
            body.push_str("\nDisabled by the operator and not available here: ");
            body.push_str(&disabled.join(", "));
            body.push_str(".\n");
        }
        let text =
            format!("---\nname: {SKILL_NAME}\ndescription: {SKILL_DESCRIPTION}\n---\n\n{body}");
        let skill = Skill::new(
            SKILL_URI,
            SkillFrontmatter::new(SKILL_NAME, SKILL_DESCRIPTION),
            SkillResources::Files(vec![SkillResource::from_bytes(SKILL_URI, text.as_bytes())]),
        );
        Self { text, skill }
    }

    /// The rendered `SKILL.md`.
    pub(super) fn text(&self) -> &str {
        &self.text
    }

    /// The `skills/list` and `skills/get` entry.
    pub(super) const fn skill(&self) -> &Skill {
        &self.skill
    }

    /// The `resources/list` entry, for clients without the extension.
    pub(super) fn resource() -> Resource {
        Resource::new(SKILL_URI, SKILL_NAME)
            .with_mime_type(SKILL_MIME_TYPE)
            .with_description(SKILL_DESCRIPTION)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(toml: &str) -> McpConfig {
        toml::from_str(toml).unwrap()
    }

    #[test]
    fn test_render_resolves_every_placeholder_under_the_prefix() {
        let skill = UsageSkill::render(&config("tool_prefix = \"x\""));

        assert!(!skill.text().contains("{{"), "{}", skill.text());
        assert!(skill.text().contains("`x_get_references`"));
        assert!(!skill.text().contains("Disabled by the operator"));
        skill.skill().validate().unwrap();
    }

    #[test]
    fn test_body_names_tools_only_through_placeholders() {
        for tool in McpTool::ALL {
            assert!(
                !BODY.contains(&format!("`{}`", tool.name())),
                "{} is not a placeholder",
                tool.name()
            );
        }
    }

    #[test]
    fn test_render_states_disabled_tools_once() {
        let skill = UsageSkill::render(&config("tools = { disabled = [\"restart_server\"] }"));

        let line = "Disabled by the operator and not available here: `restart_server`.";
        assert_eq!(skill.text().matches(line).count(), 1);
    }

    #[test]
    fn test_description_is_safe_unquoted_yaml() {
        assert!(!SKILL_DESCRIPTION.contains(": "));
        assert!(!SKILL_DESCRIPTION.contains(" #"));
    }
}
