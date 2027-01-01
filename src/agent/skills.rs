use std::path::{Path, PathBuf};

use crate::config::{config_dir, user_skills_dir};

/// Skills that work in every project. This repo's own copies are the source.
const BUILTIN: [&str; 2] = [
    include_str!("../../.codey/skills/review/SKILL.md"),
    include_str!("../../.codey/skills/test-fix/SKILL.md"),
];

const NO_DESCRIPTION: &str = "No description.";

#[derive(Debug, Clone)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub instructions: String,
    /// `(built in)` for a skill that has no file.
    pub path: PathBuf,
    /// Loaded only by `/name`, never because a request seems to fit.
    pub invoke_only: bool,
}

/// The skills in the subdirectories of `dir`.
fn skills_in(dir: &Path) -> Vec<Skill> {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries
        .filter_map(|entry| {
            let path = entry.path().join("SKILL.md");
            parse_skill(&std::fs::read_to_string(&path).ok()?, &path)
        })
        .collect()
}

fn parse_skill(text: &str, path: &Path) -> Option<Skill> {
    // Without this, files written on Windows would have no frontmatter.
    let text = text.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    let front = parse_frontmatter(&text);
    let body = if text.starts_with("---\n") {
        text.splitn(3, "---\n").nth(2).unwrap_or("")
    } else {
        &text
    };

    let instructions = if !front.instructions.is_empty() {
        front.instructions
    } else {
        body.trim().to_string()
    };

    let name = front
        .name
        .or_else(|| {
            path.parent()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().to_string())
        })
        .unwrap_or_else(|| "unnamed".to_string());

    if instructions.is_empty() {
        return None;
    }

    Some(Skill {
        name,
        description: front
            .description
            .unwrap_or_else(|| NO_DESCRIPTION.to_string()),
        instructions,
        path: path.to_path_buf(),
        invoke_only: front.invoke_only,
    })
}

#[derive(Default)]
struct Frontmatter {
    name: Option<String>,
    description: Option<String>,
    instructions: String,
    invoke_only: bool,
}

fn parse_frontmatter(text: &str) -> Frontmatter {
    let mut front = Frontmatter::default();
    let Some(rest) = text.strip_prefix("---\n") else {
        return front;
    };
    let Some(end) = rest.find("\n---\n").or_else(|| rest.find("\n---")) else {
        return front;
    };

    for line in rest[..end].lines() {
        if let Some((k, v)) = line.split_once(':') {
            let v = v.trim();
            match k.trim() {
                "name" => front.name = Some(v.to_string()),
                "description" => front.description = Some(v.to_string()),
                "instructions" => front.instructions.push_str(v),
                "invoke-only" => front.invoke_only = v.eq_ignore_ascii_case("true"),
                _ => {}
            }
        }
    }
    front
}

pub fn builtins() -> Vec<Skill> {
    let parse = |text: &&str| parse_skill(text, Path::new("(built in)"));
    BUILTIN.iter().filter_map(parse).collect()
}

/// The workspace's skills, the user's, and the built-in ones. Of those with the same
/// name, the first in this order counts.
pub fn discover_skills(workspace: &Path) -> Vec<Skill> {
    discover(workspace, user_skills_dir().or_else(config_dir).as_deref())
}

fn discover(workspace: &Path, user_dir: Option<&Path>) -> Vec<Skill> {
    let mut skills = skills_in(&workspace.join(".codey").join("skills"));
    let user = user_dir.map(skills_in).unwrap_or_default();
    for skill in user.into_iter().chain(builtins()) {
        if !skills.iter().any(|s| s.name == skill.name) {
            skills.push(skill);
        }
    }
    skills
}

/// One line for each skill that Codey may load by itself. The others would only tempt
/// the model to do unasked what they describe.
pub fn summaries(skills: &[Skill]) -> Vec<String> {
    skills
        .iter()
        .filter(|s| !s.invoke_only)
        .map(|s| format!("{}: {}", s.name, s.description))
        .collect()
}

pub fn select_for_task(skills: &[Skill], task: &str) -> Vec<Skill> {
    let task_lower = task.to_lowercase();
    skills
        .iter()
        .filter(|s| !s.invoke_only)
        .filter(|s| {
            let name = s.name.to_lowercase();
            let desc = s.description.to_lowercase();
            task_lower.contains(&name)
                || desc
                    .split_whitespace()
                    .any(|w| w.len() > 4 && task_lower.contains(w))
        })
        .cloned()
        .collect()
}

/// The skill that `/name text` invokes, and the text. The caller must have ruled out that
/// it is a command: those win over skills of the same name.
pub fn invoked<'a>(skills: &'a [Skill], input: &'a str) -> Option<(&'a Skill, &'a str)> {
    let input = input.trim().strip_prefix('/')?;
    let end = input.find(char::is_whitespace).unwrap_or(input.len());
    let (name, text) = input.split_at(end);
    let skill = skills.iter().find(|s| !name.is_empty() && s.name == name)?;
    Some((skill, text.trim()))
}

/// What a run needs from the skills.
pub struct SkillUse {
    /// The user's message for the session.
    pub message: String,
    /// The text of the loaded skills, to append to the system prompt.
    pub instructions: String,
}

/// Finds the skills for the user's input: the one it invokes, and those that fit it.
pub fn for_input(skills: &[Skill], input: &str) -> SkillUse {
    let mut message = input.to_string();
    let mut instructions = String::new();
    let mut task = input;
    let mut name = None;
    if let Some((skill, text)) = invoked(skills, input) {
        // Only this run has the skill's text. The message outlives it, so it must say
        // by itself what was asked for.
        message = format!("{}\n\n[This runs the skill `{}`", input.trim(), skill.name);
        if skill.description != NO_DESCRIPTION {
            message.push_str(&format!(": {}", skill.description));
        }
        message.push(']');
        instructions = format!(
            "\n\nSKILL: {} (the user asked for it, so follow it step by step)\n{}",
            skill.name, skill.instructions
        );
        task = text;
        name = Some(&skill.name);
    }
    for skill in select_for_task(skills, task) {
        if Some(&skill.name) != name {
            instructions.push_str(&format!(
                "\n\nSKILL: {}\n{}",
                skill.name, skill.instructions
            ));
        }
    }
    SkillUse {
        message,
        instructions,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::MAX_ITERATIONS;

    #[test]
    fn parses_frontmatter() {
        let text = "---\nname: Rust\n\
description: Rust dev help\n\
instructions: Use cargo.\n---\nBody text here.\n";
        let front = parse_frontmatter(text);
        assert_eq!(front.name.as_deref(), Some("Rust"));
        assert_eq!(front.description.as_deref(), Some("Rust dev help"));
        assert_eq!(front.instructions, "Use cargo.");
        assert!(!front.invoke_only);
    }

    #[test]
    fn line_endings_do_not_matter() {
        let unix = "---\nname: deploy\ndescription: Ship it\ninvoke-only: true\n---\nOne.\nTwo.\n";
        let windows = format!("\u{feff}{}", unix.replace('\n', "\r\n"));
        for text in [unix, &windows] {
            let skill = parse_skill(text, Path::new("dir/SKILL.md")).unwrap();
            assert_eq!(skill.name, "deploy");
            assert_eq!(skill.description, "Ship it");
            assert_eq!(skill.instructions, "One.\nTwo.");
            assert!(skill.invoke_only);
        }
    }

    #[test]
    fn only_true_makes_a_skill_invoke_only() {
        for (line, expected) in [
            ("invoke-only: true", true),
            ("invoke-only: True", true),
            ("invoke-only: false", false),
            ("invoke-only:", false),
            ("other: true", false),
        ] {
            let text = format!("---\nname: x\n{line}\n---\nBody.");
            let skill = parse_skill(&text, Path::new("x/SKILL.md")).unwrap();
            assert_eq!(skill.invoke_only, expected, "{line}");
        }
    }

    fn skill(name: &str, description: &str) -> Skill {
        Skill {
            name: name.into(),
            description: description.into(),
            instructions: format!("How to {name}."),
            path: PathBuf::from("/tmp"),
            invoke_only: false,
        }
    }

    fn names(skills: &[Skill]) -> Vec<&str> {
        skills.iter().map(|s| s.name.as_str()).collect()
    }

    #[test]
    fn selects_by_keyword() {
        let skills = [
            skill("rust", "Rust development"),
            skill("docker", "Containers"),
        ];
        let selected = select_for_task(&skills, "help me with rust code");
        assert_eq!(names(&selected), ["rust"]);
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("codey-skills-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn add(&self, dir: &str, name: &str, body: &str) {
            let dir = self.0.join(dir).join(name);
            std::fs::create_dir_all(&dir).unwrap();
            let text = format!("---\nname: {name}\ndescription: does things\n---\n{body}\n");
            std::fs::write(dir.join("SKILL.md"), text).unwrap();
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    #[test]
    fn the_workspace_wins_over_the_user_and_the_user_over_the_built_ins() {
        let tmp = TempDir::new();
        let user = tmp.0.join("user");
        let found = |name: &str| {
            let skills = discover(&tmp.0, Some(&user));
            let mut found = skills.into_iter().filter(|s| s.name == name);
            let skill = found.next().unwrap();
            assert!(found.next().is_none(), "{name} is there twice");
            skill
        };
        assert_eq!(found("review").path, Path::new("(built in)"));

        tmp.add("user", "review", "From the user.");
        tmp.add("user", "mine", "Mine.");
        assert_eq!(found("review").instructions, "From the user.");
        assert_eq!(found("mine").instructions, "Mine.");

        tmp.add(".codey/skills", "review", "From the workspace.");
        assert_eq!(found("review").instructions, "From the workspace.");
        assert_eq!(found("test-fix").path, Path::new("(built in)"));
    }

    #[test]
    fn the_built_ins_are_valid_and_run_only_when_invoked() {
        let skills = builtins();
        assert_eq!(names(&skills), ["review", "test-fix"]);
        for skill in &skills {
            assert!(skill.invoke_only, "{}", skill.name);
            assert_ne!(skill.description, NO_DESCRIPTION);
            assert!(!skill.instructions.contains("invoke-only"));
            // They tell the model how to stay below the limit.
            let limit = format!("You have {MAX_ITERATIONS} steps.");
            assert!(skill.instructions.contains(&limit), "{}", skill.name);
        }
    }

    #[test]
    fn ordinary_requests_do_not_load_the_built_ins() {
        let mut skills = builtins();
        for skill in &skills {
            assert!(select_for_task(&skills, &skill.description).is_empty());
        }
        for input in [
            "review the uncommitted changes and fix the tests",
            "run the project's checks",
            "what does /review do?",
            "/reviews",
            "/etc/hosts has a typo",
            "/",
        ] {
            let used = for_input(&skills, input);
            assert_eq!(used.message, input);
            assert_eq!(used.instructions, "", "{input}");
        }
        assert!(summaries(&skills).is_empty());

        // Without the mark they would be, so the above does test something.
        skills.iter_mut().for_each(|s| s.invoke_only = false);
        let used = for_input(&skills, "review this small change");
        assert_eq!(used.instructions.matches("SKILL: ").count(), 2);
        assert_eq!(summaries(&skills).len(), 2);
    }

    #[test]
    fn a_name_after_a_slash_invokes_a_skill() {
        let skills = [
            skill("review", ""),
            skill("test", ""),
            skill("test-fix", ""),
            skill("", ""),
        ];
        let found = |input| invoked(&skills, input).map(|(s, text)| (s.name.as_str(), text));
        assert_eq!(found("/review"), Some(("review", "")));
        assert_eq!(found(" /review  a b "), Some(("review", "a b")));
        assert_eq!(found("/review\nsrc\n"), Some(("review", "src")));
        assert_eq!(
            found("/test-fix cargo test"),
            Some(("test-fix", "cargo test"))
        );
        assert_eq!(found("/test"), Some(("test", "")));
        for input in [
            "review",
            "/Review",
            "/revie",
            "/review/a",
            "do /review",
            "/ review",
            "/",
            "",
        ] {
            assert_eq!(found(input), None, "{input}");
        }
    }

    #[test]
    fn an_invoked_skill_is_loaded_once_and_its_message_explains_itself() {
        let skills = [
            skill("deploy", "Ship the release"),
            skill("rust", "Rust development"),
            skill("plain", NO_DESCRIPTION),
        ];
        // The text names the skill too, and another one.
        let used = for_input(&skills, "/deploy the rust release, then deploy docs ");
        for skill in &skills[..2] {
            let count = used.instructions.matches(&skill.instructions).count();
            assert_eq!(count, 1, "{}", skill.name);
        }
        assert!(!used.instructions.contains("How to plain."));
        assert_eq!(
            used.message,
            "/deploy the rust release, then deploy docs\n\n\
             [This runs the skill `deploy`: Ship the release]"
        );

        let used = for_input(&skills, "/plain");
        assert_eq!(used.message, "/plain\n\n[This runs the skill `plain`]");
    }
}
