//! The briefs a coding agent gets for spec work: implement a requirement, or reconcile a
//! requirement with code that changed under it. Pure text: the caller decides which agent runs it
//! and how its changes are reviewed.

use std::fmt::Write as _;
use std::path::Path;

use crate::bootstrap::{Inventory, InventoryItem};
use crate::index::{CodeChange, CodeChangeKind, LinkRef};
use crate::model::{Feature, Requirement, Task, TaskState};
use crate::{DESIGN_FILE, REQUIREMENTS_FILE, SPEC_DIR, TASKS_FILE};

/// Most code references, changes, tasks and headings a brief lists (the agent can read the rest).
const MAX_LISTED: usize = 30;

/// How a requirement is named in the briefs: `login/REQ-3`.
fn name(feature: &Feature, req: &Requirement) -> String {
    format!("{}/{}", feature.name, req.id)
}

/// `path` relative to the project root, `/`-separated.
fn rel(root: &Path, path: &Path) -> String {
    path.strip_prefix(root).unwrap_or(path).to_string_lossy().replace('\\', "/")
}

fn spec_file(feature: &Feature, file: &str) -> String {
    format!("{SPEC_DIR}/{}/{file}", feature.name)
}

fn requirement_block(out: &mut String, feature: &Feature, req: &Requirement) {
    let _ = writeln!(out, "## The requirement ({}, line {})", spec_file(feature, REQUIREMENTS_FILE), req.line);
    if req.title.is_empty() {
        let _ = writeln!(out, "{}: {}", req.id, req.text.trim());
    } else {
        let _ = writeln!(out, "{}: {}\n{}", req.id, req.title.trim(), req.text.trim());
    }
    out.push('\n');
}

fn more(out: &mut String, shown: usize, total: usize) {
    if total > shown {
        let _ = writeln!(out, "- … and {} more", total - shown);
    }
}

fn linked_block(out: &mut String, root: &Path, links: &[LinkRef], heading: &str) {
    if links.is_empty() {
        return;
    }
    let _ = writeln!(out, "{heading}");
    for l in links.iter().take(MAX_LISTED) {
        match &l.symbol {
            Some(sym) => {
                let _ = writeln!(out, "- {}:{} `{}`", rel(root, &l.path), l.line, sym.signature);
            }
            None => {
                let _ = writeln!(out, "- {}:{}", rel(root, &l.path), l.line);
            }
        }
    }
    more(out, MAX_LISTED, links.len());
    out.push('\n');
}

fn task_line(t: &Task) -> String {
    let mark = match t.state {
        TaskState::Done => "x",
        TaskState::Doing => "-",
        TaskState::Todo => " ",
    };
    let id = if t.id.is_empty() { String::new() } else { format!("{} ", t.id) };
    format!("- [{mark}] {id}{} (line {} of {TASKS_FILE})", t.text.trim(), t.line)
}

/// The tasks that name `req` (the one to do first when `focus` is given).
fn tasks_block(out: &mut String, feature: &Feature, req: &Requirement, focus: Option<&Task>) {
    let related: Vec<&Task> = feature.tasks.iter().filter(|t| t.requirements.contains(&req.id)).collect();
    if focus.is_none() && related.is_empty() {
        return;
    }
    let _ = writeln!(out, "## Tasks ({})", spec_file(feature, TASKS_FILE));
    if let Some(t) = focus {
        let _ = writeln!(out, "Your task:\n{}\n", task_line(t));
    }
    let others: Vec<&&Task> = related.iter().filter(|t| focus.is_none_or(|f| f.line != t.line)).collect();
    if !others.is_empty() {
        let _ = writeln!(
            out,
            "{}",
            if focus.is_some() { "Other tasks for the requirement:" } else { "Tasks for the requirement:" }
        );
        for t in others.iter().take(MAX_LISTED) {
            let _ = writeln!(out, "{}", task_line(t));
        }
        more(out, MAX_LISTED, others.len());
    }
    out.push('\n');
}

fn design_block(out: &mut String, feature: &Feature) {
    if feature.design_file.is_none() || feature.design.is_empty() {
        return;
    }
    let _ = writeln!(out, "## Design notes\nRead {} before you start. Its outline:", spec_file(feature, DESIGN_FILE));
    for h in feature.design.iter().take(MAX_LISTED) {
        let depth = usize::from(h.level.saturating_sub(1)).min(5);
        let _ = writeln!(out, "{}- {}", "  ".repeat(depth), h.text.trim());
    }
    more(out, MAX_LISTED, feature.design.len());
    out.push('\n');
}

/// The brief for implementing `req` of `feature`: what to build, how to link the code back and
/// what not to touch. `task` narrows it to one task of `tasks.md`; `links` is the code that
/// already points at the requirement.
pub fn implement_prompt(
    root: &Path,
    feature: &Feature,
    req: &Requirement,
    task: Option<&Task>,
    links: &[LinkRef],
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "Implement requirement {} in this project.\n", name(feature, req));
    requirement_block(&mut out, feature, req);
    design_block(&mut out, feature);
    tasks_block(&mut out, feature, req, task);
    linked_block(
        &mut out,
        root,
        links,
        "## Code that already points at it\nIt may need to change to match the requirement as written now:",
    );
    let requirements = spec_file(feature, REQUIREMENTS_FILE);
    let tasks = spec_file(feature, TASKS_FILE);
    let id = &req.id;
    let _ = write!(
        out,
        "## How to work\n\
         1. Read {requirements} for the requirement in context and follow the project's conventions (AGENTS.md / CLAUDE.md).\n\
         2. Make the smallest change that satisfies the requirement as written. Do not implement other requirements.\n\
         3. Link the code back: put a `// spec: {id}` comment (use the language's comment syntax) on the line above \
         every function, type or test you add or change for this requirement. Without the link the requirement stays unlinked.\n\
         4. Add or update tests that show the requirement holds, and link them the same way.\n\
         5. Do not edit anything under {SPEC_DIR}/ except to tick the boxes in {tasks} for the tasks you finish. If the \
         requirement is wrong, ambiguous or cannot be met, say so in your final message instead of rewriting it.\n\
         6. Run the tests for what you changed.\n\
         7. Finish with a short summary: what you changed, where, and anything left open.\n"
    );
    out
}

/// What changed in code, one line per item.
fn changes_block(out: &mut String, changes: &[CodeChange]) {
    let _ = writeln!(out, "## What changed in the code since the last sync");
    for c in changes.iter().take(MAX_LISTED) {
        let what = match c.change {
            CodeChangeKind::Modified => "modified",
            CodeChangeKind::Removed => "removed (deleted, renamed, or no longer linked)",
            CodeChangeKind::Added => "newly linked",
        };
        let at = c.line.map_or_else(String::new, |l| format!(":{l}"));
        let _ = writeln!(out, "- {what}: {}{at} `{}`", c.path, c.symbol);
    }
    more(out, MAX_LISTED, changes.len());
    out.push('\n');
}

/// The brief for reconciling `req` with `changes` in the code that points at it: classify the
/// change and, only when the spec is out of date, propose the edit to the spec. The agent edits
/// nothing but spec files, so what it proposes is a diff of `specs/` to review.
pub fn reconcile_prompt(
    root: &Path,
    feature: &Feature,
    req: &Requirement,
    changes: &[CodeChange],
    links: &[LinkRef],
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "The code that implements requirement {} changed after the requirement was last marked in sync. \
         Decide whether the spec still describes the code, and propose a spec edit only if it does not.\n",
        name(feature, req)
    );
    requirement_block(&mut out, feature, req);
    changes_block(&mut out, changes);
    linked_block(&mut out, root, links, "## Code that points at the requirement now");
    let requirements = spec_file(feature, REQUIREMENTS_FILE);
    let id = &req.id;
    let _ = write!(
        out,
        "## How to work\n\
         1. Read the changed code. The working tree has the current state; `git log` and `git diff` show how it got there.\n\
         2. Start your final message with one line, `Classification: <kind>`, where kind is exactly one of:\n\
         \x20  - refactor: the behaviour is unchanged. Edit nothing.\n\
         \x20  - violation: the code now contradicts the requirement (a bug). Edit nothing; describe the fix in your message.\n\
         \x20  - evolution: the behaviour changed on purpose and the requirement is out of date. Update it.\n\
         \x20  - addition: the code does something the spec does not mention. Add a requirement for it.\n\
         3. For evolution, edit {requirements} so {id} says what the code does now: keep its id and heading, \
         keep the EARS form (`WHEN … THE SYSTEM SHALL …`), and change only what the code change makes untrue.\n\
         4. For addition, append a requirement to {requirements} in the same style with the next free number \
         (one more than the highest REQ-n anywhere under {SPEC_DIR}/), and name the item that should carry its \
         `// spec:` link in your message.\n\
         5. Edit only files under {SPEC_DIR}/, and nothing else in them. Never edit code or tests, and never \
         delete a requirement.\n\
         6. After the classification, give two or three sentences of reasoning that a reviewer can check against the code.\n"
    );
    out
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::code::Symbol;
    use crate::feature::parse_feature;
    use crate::model::LinkKind;

    const REQS: &str = "# Requirements: Login\n\n## REQ-1: Sign in\nWHEN valid credentials are given THE SYSTEM SHALL open a session.\n\n## REQ-2: Lockout\nIF five attempts fail THEN THE SYSTEM SHALL lock the account.\n";
    const DESIGN: &str = "# Design\n\n## Components\n\n### Session store\n";
    const TASKS: &str =
        "- [ ] 1. Open the session (REQ-1)\n- [x] 2. Count failures (REQ-2)\n- [ ] 3. Lock the account (REQ-2)\n";

    fn feature() -> Feature {
        parse_feature("login", PathBuf::from("/p/specs/login"), Some(REQS), Some(DESIGN), Some(TASKS))
    }

    fn link(path: &str, line: u32, signature: &str) -> LinkRef {
        LinkRef {
            path: PathBuf::from(path),
            line,
            kind: LinkKind::Comment,
            symbol: Some(Symbol {
                signature: signature.into(),
                start_line: line + 1,
                end_line: line + 3,
                fingerprint: "0000000000000000".into(),
            }),
        }
    }

    #[test]
    fn the_implement_brief_names_the_requirement_the_links_and_the_limits() {
        let f = feature();
        let req = f.requirement("REQ-2").unwrap();
        let prompt =
            implement_prompt(Path::new("/p"), &f, req, None, &[link("/p/src/auth.rs", 7, "fn lock(user: &str)")]);
        assert!(prompt.starts_with("Implement requirement login/REQ-2 in this project."), "{prompt}");
        assert!(prompt.contains("IF five attempts fail THEN THE SYSTEM SHALL lock the account."), "{prompt}");
        assert!(prompt.contains("specs/login/requirements.md, line"), "{prompt}");
        assert!(prompt.contains("// spec: REQ-2"), "{prompt}");
        assert!(prompt.contains("src/auth.rs:7 `fn lock(user: &str)`"), "{prompt}");
        assert!(prompt.contains("Do not edit anything under specs/ except to tick the boxes in specs/login/tasks.md"));
        // The design's headings are an outline, and only this requirement's tasks are listed.
        assert!(prompt.contains("- Components"), "{prompt}");
        assert!(prompt.contains("Tasks for the requirement:"), "{prompt}");
        assert!(prompt.contains("- [x] 2 Count failures"), "{prompt}");
        assert!(prompt.contains("- [ ] 3 Lock the account"), "{prompt}");
        assert!(!prompt.contains("Open the session"), "{prompt}");
    }

    #[test]
    fn a_task_focuses_the_brief_and_the_rest_of_its_requirement_s_tasks_follow() {
        let f = feature();
        let req = f.requirement("REQ-2").unwrap();
        let task = f.tasks.iter().find(|t| t.id == "3").unwrap();
        let prompt = implement_prompt(Path::new("/p"), &f, req, Some(task), &[]);
        assert!(prompt.contains("Your task:\n- [ ] 3 Lock the account (REQ-2) (line 3 of tasks.md)"), "{prompt}");
        assert!(prompt.contains("Other tasks for the requirement:\n- [x] 2 Count failures"), "{prompt}");
        assert!(!prompt.contains("Code that already points at it"), "{prompt}");
    }

    #[test]
    fn a_feature_without_design_or_tasks_still_gets_a_brief() {
        let f = parse_feature("login", PathBuf::from("/p/specs/login"), Some(REQS), None, None);
        let req = f.requirement("REQ-1").unwrap();
        let prompt = implement_prompt(Path::new("/p"), &f, req, None, &[]);
        assert!(!prompt.contains("## Design notes"), "{prompt}");
        assert!(!prompt.contains("## Tasks"), "{prompt}");
        assert!(prompt.contains("## How to work"), "{prompt}");
    }

    #[test]
    fn long_lists_are_cut_and_say_so() {
        let f = feature();
        let req = f.requirement("REQ-1").unwrap();
        let links: Vec<LinkRef> = (0..MAX_LISTED + 5).map(|i| link("/p/src/a.rs", i as u32 + 1, "fn f()")).collect();
        let prompt = implement_prompt(Path::new("/p"), &f, req, None, &links);
        assert!(prompt.contains("- … and 5 more"), "{prompt}");
        assert_eq!(prompt.matches("src/a.rs:").count(), MAX_LISTED);
    }

    #[test]
    fn the_reconcile_brief_lists_the_changes_and_confines_the_agent_to_the_specs() {
        let f = feature();
        let req = f.requirement("REQ-2").unwrap();
        let changes = [
            CodeChange {
                path: "src/auth.rs".into(),
                symbol: "fn lock(user: &str)".into(),
                line: Some(8),
                change: CodeChangeKind::Modified,
            },
            CodeChange {
                path: "src/old.rs".into(),
                symbol: "fn gone()".into(),
                line: None,
                change: CodeChangeKind::Removed,
            },
        ];
        let prompt = reconcile_prompt(Path::new("/p"), &f, req, &changes, &[]);
        assert!(prompt.starts_with("The code that implements requirement login/REQ-2 changed after"), "{prompt}");
        assert!(prompt.contains("- modified: src/auth.rs:8 `fn lock(user: &str)`"), "{prompt}");
        assert!(
            prompt.contains("- removed (deleted, renamed, or no longer linked): src/old.rs `fn gone()`"),
            "{prompt}"
        );
        for kind in ["refactor", "violation", "evolution", "addition"] {
            assert!(prompt.contains(&format!("- {kind}:")), "{kind} missing: {prompt}");
        }
        assert!(prompt.contains("Classification: <kind>"), "{prompt}");
        assert!(prompt.contains("Edit only files under specs/"), "{prompt}");
        assert!(prompt.contains("Never edit code or tests"), "{prompt}");
        assert!(prompt.contains("keep the EARS form"), "{prompt}");
    }

    #[test]
    fn a_title_less_bullet_requirement_is_quoted_by_its_text() {
        let f = parse_feature(
            "x",
            PathBuf::from("/p/specs/x"),
            Some("# Requirements: X\n\n- REQ-4: THE SYSTEM SHALL log in.\n"),
            None,
            None,
        );
        let req = f.requirement("REQ-4").unwrap();
        let prompt = implement_prompt(Path::new("/p"), &f, req, None, &[]);
        assert!(prompt.contains("REQ-4: THE SYSTEM SHALL log in."), "{prompt}");
    }
}

// ---------------------------------------------------------------- bootstrap

/// Most entries per inventory list in the bootstrap brief.
const MAX_BOOTSTRAP_LISTED: usize = 120;
/// Most requirements the agent is asked for.
pub const MAX_BOOTSTRAP_REQUIREMENTS: u32 = 15;

fn listed<T>(out: &mut String, title: &str, all: &[T], line: impl Fn(&T) -> String) {
    let _ = writeln!(out, "### {title} ({})", all.len());
    if all.is_empty() {
        out.push_str("(none found)\n\n");
        return;
    }
    for entry in all.iter().take(MAX_BOOTSTRAP_LISTED) {
        let _ = writeln!(out, "- {}", line(entry));
    }
    if all.len() > MAX_BOOTSTRAP_LISTED {
        let _ = writeln!(out, "(+{} more)", all.len() - MAX_BOOTSTRAP_LISTED);
    }
    out.push('\n');
}

/// The brief for drafting `specs/<feature>/requirements.md` from code that already exists.
///
/// `scope` says which part of the project the feature covers (a path or a free description),
/// `inv` is what [`crate::inventory`] found, requirement ids continue from `REQ-{first_number}`,
/// `other_features` are the features that already exist (not to be touched). With `extend` the
/// feature exists too: the agent only appends requirements for what is not covered yet.
pub fn bootstrap_prompt(
    root: &Path,
    feature: &str,
    scope: &str,
    inv: &Inventory,
    first_number: u32,
    other_features: &[String],
    extend: bool,
) -> String {
    let dir = format!("{SPEC_DIR}/{feature}");
    let requirements = format!("{dir}/{REQUIREMENTS_FILE}");
    let design = format!("{dir}/{DESIGN_FILE}");
    let scope = scope.trim();
    let scope = if scope.is_empty() { "the whole project" } else { scope };
    let n = first_number;
    let mut out = String::new();
    if extend {
        let _ = writeln!(
            out,
            "Extend the spec of the feature `{feature}` of this project with the behaviour that is not specified yet.\n\
             The feature already exists in {requirements}. Scope: {scope}.\n"
        );
    } else {
        let _ = writeln!(
            out,
            "Draft a spec for the feature `{feature}` of this project from the code that already exists. \
             Write {requirements}. Scope: {scope}.\n"
        );
    }
    let _ = writeln!(
        out,
        "## What to produce\n\
         Requirements that describe what the system does today, each backed by evidence in the code. \
         CodeCraft, not you, links the code to the requirements afterwards (it inserts the `// spec: REQ-n` \
         markers itself): do not add markers.\n"
    );
    let _ = writeln!(
        out,
        "## Where to look, in this order\n\
         1. Tests first: they state intended behaviour. Each test name and assertion tells you what is promised.\n\
         2. Then the docs (README and the headings listed below, doc comments).\n\
         3. Then the code, as evidence for what the tests and docs say and for behaviour they do not mention.\n"
    );
    let _ = write!(
        out,
        "## The format\n\
         Use EARS form: `WHEN <trigger>, THE SYSTEM SHALL <response>`, `WHILE <state>, THE SYSTEM SHALL ...`, \
         `IF <condition>, THEN THE SYSTEM SHALL ...`, `WHERE <feature is included>, THE SYSTEM SHALL ...`.\n\
         - One observable behaviour per requirement. Describe what a user or caller can see, not how it is implemented.\n\
         - At most {MAX_BOOTSTRAP_REQUIREMENTS} requirements, grouped under section headings by theme. Prefer the behaviour that matters over completeness.\n\
         - Ids continue from `REQ-{n}` (then `REQ-{next}`, ...). Never reuse an id, never renumber.\n\
         - EVERY requirement is tagged `[inferred]` in its heading, because a person has not confirmed it yet, and carries at least one evidence line.\n\
         \n\
         Exactly this shape:\n\
         \n\
         ```markdown\n\
         ## REQ-{n}: Short title [inferred]\n\
         WHEN the user saves a document, THE SYSTEM SHALL write it to disk.\n\
         - Evidence: src/save.rs: pub fn save(doc: &Document)\n\
         - Evidence: tests/save.rs: saves_the_document\n\
         ```\n\
         \n\
         The evidence line format is exactly `- Evidence: <path>: <symbol>`, one per line. `<path>` is relative to the \
         project root; `<symbol>` is the name or signature of a function or type (copy it from the inventory below when it is \
         there). CodeCraft uses these lines to place the markers, so a path or symbol that does not exist is an error.\n",
        next = n.saturating_add(1)
    );
    let others = if other_features.is_empty() {
        String::new()
    } else {
        format!(" ({})", other_features.iter().map(|f| format!("`{f}`")).collect::<Vec<_>>().join(", "))
    };
    let _ = writeln!(
        out,
        "## Rules\n\
         - Never invent behaviour without evidence. If you cannot point at a test, doc or code, leave it out.\n\
         - When something is unclear, say so in the requirement body on a line `Open question: <what you could not tell>`.\n\
         - When behaviour looks suspicious or buggy, flag it (`Open question: this looks like a bug because ...`) instead of \
         writing it up as intended.\n\
         - Write ONLY under `{dir}/`: {REQUIREMENTS_FILE}, and optionally a short outline in {design}. \
         NEVER edit code or tests, and write nothing else.\n\
         - Do not touch other features{others}.\n"
    );
    if extend {
        let _ = writeln!(
            out,
            "## Extending an existing feature\n\
             {requirements} already holds requirements. Only append new requirements, for the items listed below that no \
             requirement covers yet. Never edit, reword, renumber or delete an existing requirement. New ids continue from `REQ-{n}`.\n"
        );
    }

    let _ = writeln!(out, "## Inventory\nWhat the scan of the project found ({} files).\n", inv.files);
    let shown = |p: &str| -> String { rel(root, Path::new(p)) };
    listed(&mut out, "Tests", &inv.tests, |t| format!("{}:{} {}", shown(&t.path), t.line, t.name));
    listed(&mut out, "Documentation headings", &inv.headings, |(p, h)| format!("{}: {h}", shown(p)));
    let items: Vec<&InventoryItem> = inv.public_items.iter().filter(|i| !extend || !i.covered).collect();
    let title = if extend { "Public items not covered yet" } else { "Public items" };
    listed(&mut out, title, &items, |i| {
        format!("{}:{} {} {}", shown(&i.path), i.item.line, i.item.kind, i.item.name)
    });

    out.push_str(
        "## When you are done\n\
         End with a short summary: how many requirements you wrote, which areas of the inventory they cover, what you did \
         not cover (and why), and the open questions.\n",
    );
    out
}

#[cfg(test)]
mod bootstrap_tests {
    use super::*;
    use crate::bootstrap::TestItem;
    use crate::coverage::PublicItem;

    fn inv() -> Inventory {
        Inventory {
            files: 3,
            public_items: vec![
                InventoryItem {
                    path: "/p/src/save.rs".into(),
                    item: PublicItem { line: 4, end_line: 9, kind: "fn".into(), name: "save".into() },
                    covered: false,
                },
                InventoryItem {
                    path: "/p/src/open.rs".into(),
                    item: PublicItem { line: 1, end_line: 2, kind: "fn".into(), name: "open".into() },
                    covered: true,
                },
            ],
            tests: vec![TestItem { path: "/p/tests/save.rs".into(), name: "saves_it".into(), line: 3 }],
            headings: vec![("/p/README.md".into(), "Usage".into())],
        }
    }

    fn brief(extend: bool) -> String {
        bootstrap_prompt(Path::new("/p"), "editor", "crates/editor", &inv(), 7, &["login".to_string()], extend)
    }

    #[test]
    fn the_brief_carries_the_required_phrases() {
        let p = brief(false);
        for phrase in [
            "THE SYSTEM SHALL",
            "`WHEN <trigger>",
            "`WHILE <state>",
            "`IF <condition>, THEN THE SYSTEM SHALL",
            "`WHERE <feature",
            "## REQ-7: Short title [inferred]",
            "`REQ-8`",
            "- Evidence: <path>: <symbol>",
            "tagged `[inferred]`",
            "Open question:",
            "Never invent behaviour without evidence",
            "Write ONLY under `specs/editor/`",
            "NEVER edit code or tests",
            "(`login`)",
            "At most 15 requirements",
            "Never reuse an id",
            "do not add markers",
            "1. Tests first",
            "## When you are done",
        ] {
            assert!(p.contains(phrase), "{phrase}\n{p}");
        }
        assert!(p.find("1. Tests first") < p.find("2. Then the docs"));
        assert!(p.find("2. Then the docs") < p.find("3. Then the code"));
        assert!(p.contains("src/save.rs:4 fn save"), "paths are relative to the root: {p}");
        assert!(p.contains("tests/save.rs:3 saves_it"));
        assert!(p.contains("README.md: Usage"));
        assert!(p.contains("src/open.rs:1 fn open"), "covered items are listed when drafting");
        assert!(!p.contains("Extending an existing feature"));
    }

    #[test]
    fn extending_lists_only_uncovered_items_and_forbids_rewording() {
        let p = brief(true);
        assert!(p.contains("Never edit, reword, renumber or delete an existing requirement"));
        assert!(p.contains("src/save.rs:4 fn save"));
        assert!(!p.contains("src/open.rs:1"), "{p}");
        assert!(p.contains("continue from `REQ-7`"));
    }

    #[test]
    fn lists_are_bounded() {
        let mut big = inv();
        big.tests = (0..300).map(|i| TestItem { path: "/p/t.rs".into(), name: format!("t{i}"), line: i + 1 }).collect();
        let p = bootstrap_prompt(Path::new("/p"), "f", "", &big, 1, &[], false);
        assert!(p.contains("(+180 more)"), "{p}");
        assert!(p.contains(" t119\n") && !p.contains(" t120\n"));
        assert!(p.contains("the whole project"));
        assert!(p.contains("Do not touch other features."));
        let empty = bootstrap_prompt(Path::new("/p"), "f", "x", &Inventory::default(), u32::MAX, &[], false);
        assert!(empty.contains("(none found)"));
    }
}
