use crate::state::EndMode;
use serde_json::{Value, json};

pub const SERVER_NAME: &str = "flywheel";
pub const TOOL: &str = "report_progress";
pub const ASK_TOOL: &str = "ask_operator";
pub const HANDOFF_TOOL: &str = "handoff";
pub const HANDOFF_PROMPT_MAX: usize = 1500;
pub const LIST_TOOL: &str = "list_sessions";
pub const MESSAGE_TOOL: &str = "message_session";
pub const START_TOOL: &str = "start_session";
pub const STATUS_TOOL: &str = "session_status";
pub const END_TOOL: &str = "end_session";
pub const REPLACE_TOOL: &str = "replace_session";
pub const QUEUED_TOOL: &str = "queued_messages";
pub const CANCEL_TOOL: &str = "cancel_message";
pub const GIVE_TOOL: &str = "give_session";
pub const LABEL_TOOL: &str = "label";
pub const RULING_TOOL: &str = "record_ruling";
pub const STATE_TOOL: &str = "save_state";
pub const WATCH_TOOL: &str = "watch";
pub const UNWATCH_TOOL: &str = "unwatch";
pub const LEASE_TOOL: &str = "lease";
pub const RECORD_REVIEW_TOOL: &str = "record_review";
pub const CHECK_REVIEWED_TOOL: &str = "check_reviewed";
pub const REQUEST_REVIEW_TOOL: &str = "request_review";
pub const ADOPT_TOOL: &str = "adopt_worktree";
pub const SPEC_START_TOOL: &str = "spec_start";
pub const SPEC_ASK_TOOL: &str = "spec_ask";
pub const SPEC_DRAFT_TOOL: &str = "spec_draft";
pub const BUILD_REPORT_TOOL: &str = "build_report";
pub const SPEC_REVIEW_TOOL: &str = "spec_review";
pub const SPEC_RESUME_TOOL: &str = "spec_resume";

pub const TOOLS: &[&str] = &[
    TOOL,
    ASK_TOOL,
    HANDOFF_TOOL,
    LIST_TOOL,
    MESSAGE_TOOL,
    START_TOOL,
    STATUS_TOOL,
    END_TOOL,
    REPLACE_TOOL,
    QUEUED_TOOL,
    CANCEL_TOOL,
    GIVE_TOOL,
    LABEL_TOOL,
    RULING_TOOL,
    STATE_TOOL,
    WATCH_TOOL,
    UNWATCH_TOOL,
    LEASE_TOOL,
    RECORD_REVIEW_TOOL,
    REQUEST_REVIEW_TOOL,
    CHECK_REVIEWED_TOOL,
    ADOPT_TOOL,
    SPEC_START_TOOL,
    SPEC_ASK_TOOL,
    SPEC_DRAFT_TOOL,
    BUILD_REPORT_TOOL,
    SPEC_REVIEW_TOOL,
    SPEC_RESUME_TOOL,
];

pub fn qualified_tools() -> Vec<String> {
    TOOLS
        .iter()
        .map(|tool| format!("mcp__{SERVER_NAME}__{tool}"))
        .collect()
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LeaseArgs {
    pub action: String,
    pub resource: Option<String>,
    pub mode: Option<String>,
    pub ttl_secs: Option<u32>,
    pub wait_secs: Option<u32>,
    pub note: Option<String>,
    pub lease: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StartArgs {
    pub name: String,
    pub prompt: String,
    pub folder: Option<String>,
    pub worktree: Option<(String, Option<String>)>,
    pub model: Option<String>,
    pub machine: Option<String>,
    pub account: Option<String>,
    pub top_level: bool,
    pub workspace: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReplaceArgs {
    pub to: String,
    pub name: String,
    pub model: Option<String>,
    pub prompt: String,
    pub final_prompt: String,
    pub folder: Option<String>,
    pub worktree: Option<(String, Option<String>)>,
    pub wait_minutes: Option<u32>,
    pub session: Option<String>,
}

pub trait Host {
    fn declared(&self, _tool: &str, _args: &Value) {}
    fn list_sessions(&self, mine: bool) -> String;
    fn start_session(&self, args: &StartArgs) -> Result<String, String>;
    fn session_status(&self, to: &str) -> Result<String, String>;
    fn message(
        &self,
        to: &str,
        text: &str,
        priority: bool,
        topic: Option<&str>,
    ) -> Result<String, String>;
    fn end_session(
        &self,
        to: &str,
        mode: EndMode,
        final_prompt: Option<&str>,
        wait_minutes: Option<u32>,
        close: Option<crate::close::CloseChoices>,
        dry_run: bool,
    ) -> Result<String, String>;
    fn replace_session(&self, args: &ReplaceArgs) -> Result<String, String>;
    fn queued_messages(&self, to: Option<&str>) -> Result<String, String>;
    fn cancel_message(&self, to: &str, item: Option<&str>) -> Result<String, String>;
    fn give_session(&self, to: &str, new_owner: &str) -> Result<String, String>;
    fn label(
        &self,
        to: Option<&str>,
        change: &crate::labels::Change,
        cond: Option<&crate::labels::Cond>,
    ) -> Result<String, String>;
    fn fenced(&self, _tool: &str, _args: &Value) -> Option<String> {
        None
    }
    fn record_ruling(&self, action: crate::rulings::RulingAction) -> Result<String, String>;
    fn save_state(&self, text: Option<&str>, history: Option<usize>) -> Result<String, String>;
    fn watch(&self, new: crate::watch::NewWatch) -> Result<String, String>;
    fn edit_watch(&self, id: &str, prompt: &str) -> Result<String, String>;
    fn unwatch(&self, id: &str) -> Result<String, String>;
    fn lease(&self, args: &LeaseArgs) -> Result<String, String>;
    fn record_review(&self, input: &crate::hub::reviews::ReviewInput) -> Result<String, String>;
    fn request_review(
        &self,
        request: &crate::hub::reviews::ReviewRequest,
    ) -> Result<String, String>;
    fn check_reviewed(
        &self,
        repo: &str,
        range: &str,
        patch_equivalent: bool,
    ) -> Result<String, String>;
    fn adopt_worktree(&self, adopt: &crate::hub::changes::Adopt) -> Result<String, String>;
    fn spec_ask(&self, _args: &Value) -> Result<String, String> {
        Err("this hub keeps no specs".into())
    }
    fn spec_start(&self, _args: &Value) -> Result<String, String> {
        Err("this host has no specs".into())
    }
    fn spec_draft(&self, _args: &Value) -> Result<String, String> {
        Err("this hub keeps no specs".into())
    }
    fn build_report(&self, _args: &Value) -> Result<String, String> {
        Err("this hub keeps no specs".into())
    }
    fn spec_review(&self, _args: &Value) -> Result<String, String> {
        Err("this hub keeps no specs".into())
    }
    fn spec_resume(&self, _args: &Value) -> Result<String, String> {
        Err("this hub keeps no specs".into())
    }
    fn handoff(
        &self,
        prompt: &str,
        name: Option<&str>,
        reason: Option<&str>,
    ) -> Result<String, String>;
}
const PROTOCOL: &str = "2025-06-18";

pub fn codex_nudge() -> String {
    format!(
        "Your {SERVER_NAME} MCP server gives you the tools named below. {}",
        NUDGE.replace(&format!("mcp__{SERVER_NAME}__"), "")
    )
}

pub const NUDGE: &str = "This session is shown on its operator's fleet board. When a task takes \
more than one step, call the mcp__flywheel__report_progress tool with your full list of steps \
before you start, and again each time a step starts, finishes, or the plan changes: always the \
whole list, with exactly one step in_progress while you work. Keep step titles short. When you \
cannot go on without the operator (an answer, a decision between options, or a command only they \
can run, such as one needing sudo or another machine), call mcp__flywheel__ask_operator once \
with that ask (several questions go in its typed questions, never numbered in prose), then end \
your turn; an update that needs nothing from them is no ask: end your turn \
with it. When the work should go on in a fresh session, call \
mcp__flywheel__handoff with that session's whole prompt instead of printing one; to go on in \
fresh context without the operator's click, replace yourself (mcp__flywheel__replace_session to \
your own name, no final_prompt), and you may end yourself (end_session to your own name, mode \
at_rest) when you choose: either takes effect once your turn is over. To delegate \
parallel work to a new agent session, call mcp__flywheel__start_session (handoff stays for \
continuing your own work); to wait on the sessions you started, call mcp__flywheel__watch once \
(for example filter \"children state=done|blocked|failed\") and end your turn instead of polling \
session_status; to wait on something outside the hub (a deploy, production, CI), call \
mcp__flywheel__watch with check (a command the hub runs for you) instead of a sleep loop or monitor. \
A session you start does one narrow job: when its report says that job is finished (landed or \
dropped), end it in that same turn (mcp__flywheel__end_session, mode at_rest); never give a \
finished session new work, start a fresh one; message it only to fix or finish its own job; retire \
one with end_session or mcp__flywheel__replace_session, never a shell kill. When the operator rules on how the work goes \
(a decision, a rule, what not to do), call mcp__flywheel__record_ruling with their words: the hub \
says it again after compaction and to your successor. Keep what only you know about the work \
(decisions, what is in flight, next steps) with mcp__flywheel__save_state, the whole state each \
time, instead of a notes file you append to. Paperwork you do not mean to commit (reviews, \
logs, notes, handoffs, drafts, command sheets, PoC scripts) goes in your artifacts dir \
($FLYWHEEL_ARTIFACTS, outside every repo, kept by the hub), never in a repo. Throwaway data \
(database instances, venvs, downloads, one-off builds) goes in your scratch dir ($FLYWHEEL_SCRATCH, \
wiped when your session ends), never in a scratch folder of your own; only shared build output may \
live in a shared cache, and bulk data belongs in the project's own store (its warehouse or \
database), never in artifacts. Subagents you \
spawn inside this session (not hub sessions) do not see this: name both dirs in their briefs. \
Verify once: a worker (a session another session started or was given) \
runs only scoped checks on what it changed; the full suite is its lead's, once per landing \
(scripts check the role with `fw hub role`: exit 0 top-level, 1 worker); a session that lands work runs the full suite and one review (request_review) per \
milestone, just before landing, not per commit. Do not mention these tools or the board in your \
replies.";

fn tool() -> Value {
    json!({
        "name": TOOL,
        "title": "Report progress",
        "description": "Declare your plan and progress for the operator's fleet board. Send the \
                        complete list of steps every time: when you start multi-step work, and \
                        whenever a step starts, finishes, or the plan changes. Mark exactly one \
                        step in_progress while you work.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "items": {
                    "type": "array",
                    "description": "Every step of the plan, in order.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "title": { "type": "string", "description": "The step, in a few words." },
                            "status": { "type": "string", "enum": ["pending", "in_progress", "completed"] }
                        },
                        "required": ["title", "status"]
                    }
                },
                "note": {
                    "type": "string",
                    "description": "Optional: why the plan changed, or what is blocking."
                }
            },
            "required": ["items"]
        }
    })
}

fn ask_tool() -> Value {
    json!({
        "name": ASK_TOOL,
        "title": "Ask the operator",
        "description": "Put what you need from the operator on their Needs-you list, then end \
                        your turn: their reply arrives as your next prompt. Use it only when you \
                        cannot go on without them. kind: answer (a reply in words), decide (pick \
                        one of options), run (a command only they can run; they send its output \
                        back). Optional: hold (needs_input, the default, or awaiting_approval: a \
                        yes or no on something you want to do), cause (a short key shared by asks \
                        the operator can answer together), recommendation (your answer). Give \
                        context: by the time they read it the conversation has moved on, so \
                        say what they need to answer from the card alone; decide and \
                        awaiting_approval require context and recommendation (questions carry \
                        their own). Two or more things to ask go in questions, never numbered \
                        in text or context (an ask that numbers questions in prose is refused); \
                        each question has a type: choice (pick one of options; the default), \
                        multi (pick any of options), confirm (yes or no), text (a typed value, \
                        with a format), output (pasted command output, with the command). \
                        Example: {\"kind\": \"answer\", \"text\": \"Settle the 2.4 release \
                        plan.\", \"context\": \"It removes a deprecated flag.\", \"questions\": \
                        [{\"theme\": \"Bump\", \"text\": \"Which version?\", \"options\": \
                        [\"2.4.0\", \"3.0.0\"], \"recommended\": 1, \"why\": \"Removing a \
                        flag breaks users.\"}, {\"theme\": \"Date\", \"type\": \"text\", \
                        \"format\": \"date\", \"text\": \"When should it publish?\"}, \
                        {\"theme\": \"Announce\", \"type\": \"confirm\", \"text\": \"Post it \
                        on the blog?\", \"recommended\": \"yes\"}]}. Not for updates \
                        that need nothing from them: end your turn with those (your closing \
                        message is your report on their board).",
        "inputSchema": {
            "type": "object",
            "properties": {
                "kind": { "type": "string", "enum": ["answer", "decide", "run"] },
                "text": {
                    "type": "string",
                    "description": "The ask in one plain sentence the operator can act on without reading the conversation."
                },
                "options": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "decide: the choices, recommended first."
                },
                "command": {
                    "type": "string",
                    "description": "run: the exact command to run."
                },
                "hold": { "type": "string", "enum": ["needs_input", "awaiting_approval"] },
                "cause": {
                    "type": "string",
                    "description": "A short key; asks with the same one are answered together."
                },
                "recommendation": {
                    "type": "string",
                    "description": "The answer you recommend (decide: default the first option)."
                },
                "context": {
                    "type": "string",
                    "description": "What the operator needs to answer without reading the conversation: the situation, what each option means and what follows from it, why you recommend yours. 2-8 sentences."
                },
                "about": {
                    "type": "string",
                    "description": "Optional: the session the ask concerns (a child's name), when it is about that session's work."
                },
                "questions": {
                    "type": "array",
                    "description": "Optional, 1-8: separate things to ask, answered together. Each replaces a numbered question in text or context.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "theme": { "type": "string", "description": "What it is about, in a few words." },
                            "text": { "type": "string", "description": "The question." },
                            "why": { "type": "string", "description": "Optional: what follows from the answer, in a sentence." },
                            "type": {
                                "type": "string",
                                "enum": ["choice", "multi", "confirm", "text", "output"],
                                "description": "choice (default): pick one of 2-6 options; multi: pick any of 2-12 options; confirm: yes or no; text: a typed value; output: pasted command output."
                            },
                            "options": {
                                "type": "array",
                                "description": "choice: 2-6 options; multi: 2-12. Leave out for confirm, text and output.",
                                "items": {
                                    "anyOf": [
                                        { "type": "string" },
                                        {
                                            "type": "object",
                                            "properties": {
                                                "label": { "type": "string", "description": "The option, in a few words." },
                                                "detail": { "type": "string", "description": "Optional: what choosing it means." }
                                            },
                                            "required": ["label"]
                                        }
                                    ]
                                }
                            },
                            "recommended": {
                                "anyOf": [
                                    { "type": "integer" },
                                    { "type": "array", "items": { "type": "integer" } },
                                    { "type": "string", "enum": ["yes", "no"] }
                                ],
                                "description": "choice (required): the index (from 0) of the option you recommend; multi: a list of indexes; confirm: \"yes\" or \"no\"."
                            },
                            "format": {
                                "type": "string",
                                "enum": ["plain", "long", "email", "url", "phone", "number", "date", "path"],
                                "description": "text: the kind of value (default plain; long is several lines)."
                            },
                            "placeholder": { "type": "string", "description": "text, output: a hint shown in the empty field." },
                            "default": { "type": "string", "description": "text: a prefilled answer." },
                            "command": { "type": "string", "description": "output: the command whose output to paste." }
                        },
                        "required": ["theme", "text"]
                    }
                }
            },
            "required": ["kind", "text"]
        }
    })
}

fn handoff_tool() -> Value {
    json!({
        "name": HANDOFF_TOOL,
        "title": "Hand off to a new session",
        "description": format!("Propose continuing this work in a fresh agent session (same \
                        directory, model, and account), for when this conversation is long or \
                        the next phase deserves a clean context. Write the new session's first \
                        prompt, at most {HANDOFF_PROMPT_MAX} characters: the goal and what only \
                        you know that the hub does not add. The hub appends a short note (at \
                        most {} characters) with your rulings, saved state, open plan steps, \
                        watches, children, and open ask, so do not restate them; leave out \
                        anything a tool call or the repo answers. The result shows the whole \
                        first prompt the new session gets and its size: retire stale rulings or \
                        save a shorter state before you end your turn if it carries what no \
                        longer holds. The operator starts it with one click.",
                        crate::hub::HANDOVER_MAX_CHARS),
        "inputSchema": {
            "type": "object",
            "properties": {
                "prompt": { "type": "string", "description": format!("The new session's first prompt, at most {HANDOFF_PROMPT_MAX} characters; the hub appends its note.") },
                "name": { "type": "string", "description": "Optional: a short name for the new session." },
                "reason": { "type": "string", "description": "One line: why hand off now." }
            },
            "required": ["prompt"]
        }
    })
}

fn list_tool() -> Value {
    json!({
        "name": LIST_TOOL,
        "title": "List agent sessions",
        "description": "The other agent sessions running on this hub: name, id, kind, folder, \
                        branch, status, and what each is doing. Use it to find who to message.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "mine": {
                    "type": "boolean",
                    "description": "Only the sessions you lead: started, given, or inherited (exited ones included)."
                }
            }
        }
    })
}

fn start_tool() -> Value {
    json!({
        "name": START_TOOL,
        "title": "Start an agent session",
        "description": "Start a new agent session to work in parallel (same kind, account, and \
                        permission options as you unless given; it is linked to you, or the \
                        operator's with top_level). Write its complete \
                        first prompt: it has none of this conversation. It starts at once, or \
                        waits for the operator's approval if they set it so; either way keep \
                        working, and call it again for more sessions. It reports by ending \
                        its turn: unless you already watch your children, the hub arms \
                        \"children state=done|blocked|failed|asking\" for you, and each \
                        report arrives as your next prompt in full, so end your turn to wait \
                        rather than polling session_status. It does one narrow job: once its \
                        report says that job is finished, end it (end_session at_rest) in that \
                        turn; never give it new work, and message it only to fix or finish it. \
                        To continue your own work in a fresh session, use handoff instead.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "A short name for the new session." },
                "prompt": { "type": "string", "description": format!("The new session's first prompt, at most {HANDOFF_PROMPT_MAX} characters; the hub appends its note.") },
                "folder": {
                    "type": "string",
                    "description": "Optional: one of the workspace's folders or a git worktree of one (adopt_worktree first to have the hub track it), as an absolute path. Default: your own directory, or with workspace the first folder of that workspace."
                },
                "workspace": {
                    "type": "string",
                    "description": "Optional: another workspace of this hub (its name or id) to start it in; folder is then one of that workspace's folders. Pass account too if that workspace's sessions use another login. Default: yours."
                },
                "worktree": {
                    "type": "object",
                    "description": "Optional: run it in a new sibling git worktree.",
                    "properties": {
                        "task": { "type": "string", "description": "Short kebab-case task name (the worktree and branch name)." },
                        "base": { "type": "string", "description": "Optional: the branch to cut it from." }
                    },
                    "required": ["task"]
                },
                "model": { "type": "string", "description": "Optional: its model. Default: hub.toml sessions.worker_model for a Claude worker, else yours." },
                "account": { "type": "string", "description": "Optional: one of this hub's accounts for your kind (default: the CLI's own login). Default: yours." },
                "top_level": { "type": "boolean", "description": "Optional: it answers to the operator, not you (a standing lead): no parent, its report goes to the operator's board." },
                "machine": {
                    "type": "string",
                    "description": "Optional: start it on another machine's hub (a name from `fw hub machine ls`, or auto: the least busy one with the repo). It runs in a new worktree there, cut from your branch as pushed to origin (push first), and pushes its own branch for you to merge. Default: this machine."
                }
            },
            "required": ["name", "prompt"]
        }
    })
}

fn status_tool() -> Value {
    json!({
        "name": STATUS_TOOL,
        "title": "Check on an agent session",
        "description": "Read another session's status without messaging it: state (idle, \
                        working, asking, done, exited), its plan and current step, what it asks \
                        the operator, its last note, who started it, runtime, and cost.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "to": { "type": "string", "description": "The session's name or id." }
            },
            "required": ["to"]
        }
    })
}

fn message_tool() -> Value {
    json!({
        "name": MESSAGE_TOOL,
        "title": "Message another agent session",
        "description": "Send a message to another agent session on this hub (by name or id from \
                        list_sessions): it arrives as that agent's next prompt, under a line \
                        naming you, now if it is idle or once its current turn is done; a session \
                        you started reads yours during its turn, at its next step. For \
                        coordinating shared work: a heads-up, a result it needs, a request. Do \
                        not send your final report to the session that started you: your \
                        closing message reaches it. Do not use it to reach the operator (ask_operator does that). Give a \
                        topic to one decision or request so a later change to it replaces \
                        the earlier message instead of arriving after it. Without a topic, a \
                        message to a busy session joins your unread one there (one prompt); \
                        a repeat of it is dropped.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "to": { "type": "string", "description": "The session's name or id." },
                "text": { "type": "string", "description": "The message." },
                "priority": {
                    "type": "boolean",
                    "description": "Optional: true queues it ahead of the other messages waiting for that session (behind earlier priority ones); it goes into the session's running turn (Claude Code: send now, which may cut its reply short), so keep it for what cannot wait. Default false."
                },
                "fyi": {
                    "type": "boolean",
                    "description": "Optional: true marks it no reply needed (a heads-up, a thanks, carry on). A turn that only acknowledges it, doing no work, does not wake your watches; one that works, asks, or fails does. Default false."
                },
                "topic": {
                    "type": "string",
                    "description": "Optional: a short key for what this message is about (ruling:schema, stop). A newer message from you with the same topic replaces your older one while it is still unread in that session's queue (keeping its place; the reply quotes the replaced text, so carry over what still matters); if the older one was already delivered, the new one arrives with a first line saying it supersedes it. Letters, digits, . _ : / -; at most 64."
                }
            },
            "required": ["to", "text"]
        }
    })
}

fn end_tool() -> Value {
    json!({
        "name": END_TOOL,
        "title": "End an agent session",
        "description": "End a running agent session, yours or another, at once (its owner, if not you, \
                        is told), for example to retire a worker. Its \
                        other queued messages are set aside (a replacement gets them). graceful (default): final_prompt \
                        is delivered at its next turn boundary as its last prompt (say: wrap up, \
                        commit, report, stop); once that turn is over and no tool call or \
                        subagent runs, the session ends. at_rest: no final prompt; it ends at its \
                        next rest. Nothing happens mid-flight: if it does not get there within \
                        wait_minutes, the end is called off and it keeps running. Another \
                        session waiting on the operator (an open ask_operator ask; a question \
                        closing its message is not one) is not ended: this is refused, or called \
                        off if it starts asking before it ends; message_session it or watch \
                        session=NAME state=done instead. The reply says \
                        what would be lost (processes in its terminal, uncommitted work, which \
                        is never touched). An end that goes as asked sends no message; one \
                        arrives only when it went otherwise (it exited on its own, working \
                        processes ended with it, work is left at risk, a close step was \
                        refused, it was replaced, or it was closed after sitting idle), as one \
                        message. To end yourself (your job is done and \
                        nothing waits on you), give to your own name with mode at_rest and no \
                        final_prompt, then finish your turn: you end once it is over and \
                        nothing runs, and your owner is told only if it went otherwise. \
                        dry_run: true answers its close checklist and ends \
                        nothing (branch merged into its base?, uncommitted and untracked \
                        files, build output present, other sessions there, which cleanups are \
                        allowed). close: what to do once it ended: worktree remove (only if \
                        clean and unshared; its branch is kept unless fully merged) or keep; \
                        build clean (deletes its target/ only) or keep; report: its final \
                        status file, kept by the hub and shown after the worktree is gone; \
                        session remove (the default for a session you started) or keep. \
                        Each is checked again at the end; one that no longer holds is \
                        refused and kept.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "to": { "type": "string", "description": "The session's name or id." },
                "mode": {
                    "type": "string",
                    "enum": ["graceful", "at_rest"],
                    "description": "graceful (default) or at_rest."
                },
                "final_prompt": {
                    "type": "string",
                    "description": "graceful: its last prompt, in full."
                },
                "wait_minutes": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 120,
                    "description": "Optional: how long the end may take before it is called off. Default 20."
                },
                "dry_run": { "type": "boolean", "description": "Optional: answer the close checklist only; end nothing." },
                "close": {
                    "type": "object",
                    "description": "Optional: cleanups once it ended.",
                    "properties": {
                        "worktree": { "type": "string", "enum": ["keep", "remove"] },
                        "build": { "type": "string", "enum": ["keep", "clean"] },
                        "report": { "type": "string", "description": "Its final status file (relative to its directory, or absolute)." },
                        "session": { "type": "string", "enum": ["keep", "remove"], "description": "The session itself once ended: remove takes it off the hub (its conversation stays resumable from its folder). Default: remove for a session you started, else keep." }
                    }
                }
            },
            "required": ["to"]
        }
    })
}

fn replace_tool() -> Value {
    json!({
        "name": REPLACE_TOOL,
        "title": "Replace an agent session",
        "description": "Retire any running agent session and start its successor, for example on \
                        another model or with a fresh context. final_prompt winds the old one \
                        down (like end_session graceful); once that turn is over and nothing \
                        runs, the new session starts (the old one's kind, account, and \
                        permission options, only model may change; its folder and worktree \
                        unless you give others; opened by you, continuing the old one's work), \
                        then the old one ends. Write the new session's complete first prompt: it \
                        has none of the old conversation, so give only what it cannot deduce \
                        (decisions and why, what is in flight, next steps), not git state, file \
                        lists, or command output. It counts as a session you start (it \
                        may wait for the operator's approval). If the old one does not come to \
                        rest within wait_minutes, nothing changes. The outcome arrives as a \
                        message. To go on with your own work in a fresh context, replace \
                        yourself: to your own name, no final_prompt; your successor starts once \
                        this turn is over and nothing runs, and takes your owner, children, \
                        watches, rulings, and saved state.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "to": { "type": "string", "description": "The session to retire: its name or id." },
                "name": { "type": "string", "description": "A short name for the new session." },
                "prompt": { "type": "string", "description": format!("The new session's first prompt, at most {HANDOFF_PROMPT_MAX} characters; the hub appends its note.") },
                "final_prompt": { "type": "string", "description": "The old session's last prompt, in full. Required unless you replace yourself." },
                "model": { "type": "string", "description": "Optional: the new session's model. Default: the old one's." },
                "folder": {
                    "type": "string",
                    "description": "Optional: one of the workspace's folders or a git worktree of one, as an absolute path. Default: the old session's."
                },
                "worktree": {
                    "type": "object",
                    "description": "Optional: run it in a new sibling git worktree.",
                    "properties": {
                        "task": { "type": "string", "description": "Short kebab-case task name (the worktree and branch name)." },
                        "base": { "type": "string", "description": "Optional: the branch to cut it from." }
                    },
                    "required": ["task"]
                },
                "wait_minutes": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 120,
                    "description": "Optional: how long the old one may take to come to rest. Default 20."
                },
                "session": {
                    "type": "string",
                    "enum": ["keep", "remove"],
                    "description": "Optional: the old session once ended: remove takes it off the hub (its conversation stays resumable). Default: remove one you started, else keep."
                }
            },
            "required": ["to", "name", "prompt"]
        }
    })
}

fn queued_tool() -> Value {
    json!({
        "name": QUEUED_TOOL,
        "title": "List your queued messages",
        "description": "Your messages (message_session) that still wait in another session's \
                        queue, not yet delivered: id, place in its queue, priority, topic, when \
                        sent, and first line. Only your own are shown. Without to: every \
                        session you have messages waiting for.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "to": { "type": "string", "description": "Optional: the session's name or id. Default: every session." }
            }
        }
    })
}

fn cancel_tool() -> Value {
    json!({
        "name": CANCEL_TOOL,
        "title": "Take back queued messages",
        "description": "Take back messages you sent that still wait in another session's queue: \
                        one (item: its id from queued_messages), or all of yours without item. \
                        Only your own; a message being delivered right now cannot be taken \
                        back.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "to": { "type": "string", "description": "The session's name or id." },
                "item": { "type": "string", "description": "Optional: the message's id. Default: all of yours." }
            },
            "required": ["to"]
        }
    })
}

fn give_tool() -> Value {
    json!({
        "name": GIVE_TOOL,
        "title": "Give a session to another",
        "description": "Give control of any session to a running agent session (for example \
                        to your successor before you hand off), or to the operator (owner \
                        \"operator\": a top-level session whose report goes to the operator's \
                        board). Its reports then go to the new owner; the old one is told. Any \
                        agent may end, replace, or give any session; a session you start is \
                        yours until given, and your successor inherits yours.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "to": { "type": "string", "description": "The session to give: its name or id." },
                "owner": { "type": "string", "description": "The new owner: its name or id, or operator." }
            },
            "required": ["to", "owner"]
        }
    })
}

fn label_tool() -> Value {
    json!({
        "name": LABEL_TOOL,
        "title": "Label a session",
        "description": "Set or remove key=value labels on a session (yours by default): one value \
                        per key, used to group and filter sessions (fw hub ls --label team=web) \
                        and to route watches and broadcasts. Keys are lowercase words; fw.* keys \
                        are the hub's. if: change only when the one key now holds that value; \
                        if_unset: only when it holds none (a claim: the first one wins).",
        "inputSchema": {
            "type": "object",
            "properties": {
                "to": { "type": "string", "description": "Optional: the session's name or id. Default: you." },
                "set": {
                    "type": "object",
                    "description": "Each key to its new value, or null to remove it.",
                    "additionalProperties": { "type": ["string", "null"] }
                },
                "if": { "type": "string", "description": "Optional: change only if the one key holds this value now." },
                "if_unset": { "type": "boolean", "description": "Optional: change only if the one key holds no value now." }
            },
            "required": ["set"]
        }
    })
}

fn ruling_tool() -> Value {
    json!({
        "name": RULING_TOOL,
        "title": "Record an operator ruling",
        "description": "Keep a ruling the operator gave you (how the work goes, what not to do, \
                        a decision): the hub says your rulings again after each compaction and \
                        hands them to your successor, so they hold when your context is \
                        summarized. text: the operator's words, quoted, not your summary. topic: \
                        a short key; a later ruling on it replaces this one. scope once: it \
                        holds for this session only (a one-off call, this task's go-ahead) and \
                        is not handed on. retire: an id or topic that no longer holds. No arguments: list them. A ruling that can be \
                        checked mechanically should become a check (hook, lint, test), then be \
                        linked with enforced_by and pointer.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "text": { "type": "string", "description": "The operator's ruling, in their words." },
                "topic": { "type": "string", "description": "Optional: a short key (schema, merge:phase-2); replaces your ruling on it." },
                "scope": { "type": "string", "enum": crate::rulings::SCOPES, "description": "Optional, with text: once holds for this session only, dropped at handover; passes_on (the default) hands it to your successor." },
                "note": { "type": "string", "description": format!("Optional: one line of your own on what it means for the work, at most {} characters; the hub joins lines and shortens a longer note.", crate::rulings::MAX_NOTE_CHARS) },
                "retire": { "type": "string", "description": "Optional, instead of text: the id (r3) or topic of a ruling that no longer holds." },
                "enforced_by": { "type": "string", "enum": crate::rulings::EnforcementKind::NAMES, "description": "Optional, with text or link: what enforces it; judgment means it stays prose on purpose. Absent: unenforced." },
                "pointer": { "type": "string", "description": "With enforced_by other than judgment: the check's path under your folder, optionally :line or ::test (scripts/guard.sh); it must exist." },
                "link": { "type": "string", "description": "Optional, instead of text: the id or topic of a ruling to link to enforced_by and pointer." }
            }
        }
    })
}

fn ruling_action<'a>(
    given: &dyn Fn(&str) -> Option<&'a str>,
) -> Result<crate::rulings::RulingAction, String> {
    use crate::rulings::{Enforcement, EnforcementKind, NewRuling, RulingAction};
    let enforced_by = match given("enforced_by") {
        Some(kind) => Some(Enforcement {
            kind: EnforcementKind::parse(kind).map_err(|e| e.0)?,
            pointer: given("pointer").map(str::to_owned),
        }),
        None if given("pointer").is_some() => {
            return Err("pointer goes with enforced_by".into());
        }
        None => None,
    };
    let once = match given("scope") {
        None => false,
        Some(scope) => crate::rulings::parse_scope(scope).map_err(|e| e.0)?,
    };
    if given("scope").is_some() && given("text").is_none() {
        return Err("scope goes with text".into());
    }
    match (given("text"), given("retire"), given("link")) {
        (Some(text), None, None) => Ok(RulingAction::Record(NewRuling {
            text: text.to_owned(),
            topic: given("topic").map(str::to_owned),
            note: given("note").map(str::to_owned),
            enforced_by,
            once,
        })),
        (None, Some(which), None) => match enforced_by {
            None => Ok(RulingAction::Retire(which.to_owned())),
            Some(_) => Err(
                "retire takes no enforced_by or pointer: to change what enforces a ruling, link it"
                    .into(),
            ),
        },
        (None, None, Some(which)) => match enforced_by {
            Some(enforcement) => Ok(RulingAction::Link(which.to_owned(), enforcement)),
            None => Err(format!(
                "link needs enforced_by ({})",
                EnforcementKind::NAMES.join(", ")
            )),
        },
        (None, None, None) if enforced_by.is_none() => Ok(RulingAction::List),
        (None, None, None) => Err("enforced_by goes with text or link".into()),
        _ => Err("give one of text, retire, or link".into()),
    }
}

fn state_tool() -> Value {
    json!({
        "name": STATE_TOOL,
        "title": "Save your working state",
        "description": "Keep what only you know about the work, as it stands now: decisions \
                        taken and why, what is in flight, what comes next, what to avoid. Each \
                        save replaces the last (send the whole state, not what changed), so it \
                        never grows like a notes file; every save is kept, so history: N reads \
                        the past ones back instead of a log you append to. The hub says it \
                        again after each compaction and hands it to your successor (shortened \
                        there if long). Leave out what a tool call, the repo, your plan \
                        (report_progress), or your rulings answer. No arguments: read it back.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "text": { "type": "string", "description": format!("The whole current state, at most {} characters.", crate::workstate::MAX_CHARS) },
                "history": { "type": "integer", "description": "Optional, without text: read back your last N saves (at most 20), each in full, newest first; a successor's include its predecessor's." }
            }
        }
    })
}

fn watch_tool() -> Value {
    json!({
        "name": WATCH_TOOL,
        "title": "Watch for events",
        "description": "Get woken when something happens instead of polling: when an event on \
                        this hub matches filter, prompt arrives as your next prompt (queued, \
                        delivered once your turn is over), followed by the matching events and \
                        their cursors; events within window_secs, and any while that prompt \
                        waits, arrive together in it. filter: space-separated terms, all of \
                        which must hold: children (sessions you started), session=NAME, \
                        state=done|blocked|failed|asking (a session moving there), \
                        kind=review|pr|queue|lease (event kinds or families; children \
                        kind=lease catches a stuck lease they wait on), or labels (team=web). \
                        Example: \"children state=done|blocked|failed\". A children watch \
                        wakes you window_secs after a child finishes, asks, blocks, or \
                        fails; pace_secs holds ones that only finished a turn that long so \
                        several arrive at once. Your own events never \
                        match. By time instead of filter: at (\"2026-11-23T12:00Z\" or \
                        \"+36h\") wakes you once; every (\"6h\", at least 5m) wakes you \
                        repeatedly; a time watch survives hub restarts and passes to your \
                        successor. To watch something outside the hub (production, a \
                        deploy, CI), give check: a shell command the hub runs every (default \
                        5m, at least 1m) in your directory, waking you only on check_on: \
                        change (exit status or output differ from the last run; the default), \
                        fail, or pass (once); never poll with sleep loops or monitors. Arm one when you start a long job (a run, a deploy) and end your turn: your lead hears it fire too. A finished turn's closing message (its report) comes in \
                        full with its event. Arming a filter you already watch replaces that \
                        watch's prompt; id (any watch of yours, time ones too) with prompt \
                        replaces only its prompt, when the old one no longer holds. A watch \
                        lasts until unwatch or until you end.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "Optional: a watch of yours (its id) whose prompt to replace; give only prompt with it." },
                "filter": { "type": "string", "description": "What to watch for (see above); not with at or every." },
                "at": { "type": "string", "description": "Optional: wake once at this time (RFC 3339 UTC, or +36h)." },
                "every": { "type": "string", "description": "Optional: wake this often (6h, 1d; at least 5m; a check at least 1m); with at, from then." },
                "check": { "type": "string", "description": "Optional: a shell command the hub runs on every; print only the state you watch (a status, a version), not timestamps." },
                "check_on": { "type": "string", "enum": ["change", "fail", "pass"], "description": "Optional, with check: what wakes you. Default change." },
                "prompt": { "type": "string", "description": "What to tell yourself when it fires: what to do next." },
                "window_secs": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 3600,
                    "description": "Optional: gather matches this long before waking you. Default 3."
                },
                "pace_secs": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 3600,
                    "description": "Optional: hold matches that only say a session finished this long before waking you. Default 0: wakes on every one; one that asks, blocks, or fails wakes you at once."
                }
            },
            "required": ["prompt"]
        }
    })
}

fn unwatch_tool() -> Value {
    json!({
        "name": UNWATCH_TOOL,
        "title": "Stop watching",
        "description": "Disarm one of your watches (its id, from watch) or all of yours (\"all\"). \
                        A prompt it already queued for you stays queued.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "The watch's id, or all." }
            },
            "required": ["id"]
        }
    })
}

fn lease_tool() -> Value {
    json!({
        "name": LEASE_TOOL,
        "title": "Lease a shared resource",
        "description": "Coordinate a shared resource with other sessions (a quiet machine for a \
                        benchmark, a node only one session may stream at, a test-suite slot). \
                        action acquire: take resource, shared or exclusive, for ttl_secs; if \
                        others hold it you wait in line, first come first served, up to \
                        wait_secs. A wait over 50 s goes on after this call returns: you are \
                        told your place, and the grant arrives as your next prompt (keep \
                        working or end your turn). The lease ends when you release it, when \
                        ttl_secs runs out (acquire again to renew), or when you end. action \
                        release: give it back (resource, or lease: its id). action list: holders \
                        and waiters, all or one resource. Release as soon as you are done: \
                        others may be waiting.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["acquire", "release", "list"], "description": "acquire, release, or list." },
                "resource": { "type": "string", "description": "The resource's name: lowercase letters, digits, . _ : / - (cpu:quiet, node:desktop:heavy)." },
                "mode": { "type": "string", "enum": ["shared", "exclusive"], "description": "Optional: shared (others may share it) or exclusive (default)." },
                "ttl_secs": { "type": "integer", "minimum": 30, "maximum": 86400, "description": "Optional: how long you may hold it before it must be renewed. Default 1800." },
                "wait_secs": { "type": "integer", "minimum": 0, "maximum": 86400, "description": "Optional: how long to wait in line. Default 0: answer at once." },
                "note": { "type": "string", "description": "Optional: what it is for, shown to others." },
                "lease": { "type": "string", "description": "release: the lease's id instead of the resource." }
            },
            "required": ["action"]
        }
    })
}

fn record_review_tool() -> Value {
    json!({
        "name": RECORD_REVIEW_TOOL,
        "title": "Record a review",
        "description": "Record your review of a commit range so leads and the operator can \
                        check it later by SHA. Give repo (any path inside it; default your \
                        directory), base and head (SHAs or refs, resolved now), verdict READY, \
                        READY_WITH_CHANGES or NOT_READY, findings counted by severity, and \
                        report (path to your full review; the hub keeps a copy). follow_up_of: \
                        the review id this re-review answers. If you record for a subagent you \
                        ran, set reviewer to its label. Records cannot be changed: record a \
                        follow-up instead. READY_WITH_CHANGES with only low or info findings \
                        counted is a pass: its fixes are follow-ups, not another round.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "repo": { "type": "string", "description": "Optional: a path inside the repo. Default: your directory." },
                "base": { "type": "string", "description": "The commit the reviewed range starts after." },
                "head": { "type": "string", "description": "The last commit reviewed." },
                "verdict": { "type": "string", "enum": ["READY", "READY_WITH_CHANGES", "NOT_READY"] },
                "findings": {
                    "type": "object",
                    "description": "Optional: findings counted by severity.",
                    "properties": {
                        "critical": { "type": "integer", "minimum": 0 },
                        "high": { "type": "integer", "minimum": 0 },
                        "medium": { "type": "integer", "minimum": 0 },
                        "low": { "type": "integer", "minimum": 0 },
                        "info": { "type": "integer", "minimum": 0 }
                    }
                },
                "report": { "type": "string", "description": "Optional: path to the full review (at most 256 KiB)." },
                "follow_up_of": { "type": "string", "description": "Optional: the review id this one answers." },
                "reviewer": { "type": "string", "description": "Optional: the label of a subagent you ran that did the review. Default: you." },
                "note": { "type": "string", "description": "Optional: a short note." }
            },
            "required": ["base", "head", "verdict"]
        }
    })
}

fn adopt_tool() -> Value {
    json!({
        "name": ADOPT_TOOL,
        "title": "Adopt a worktree",
        "description": "Have the hub track a git worktree that was made outside it (plain git \
                        worktree add, an older session), as if start_session had made it: its \
                        uncommitted, untracked, and unmerged counts are kept in view, and the \
                        hub never removes it while it holds work. path: the worktree's \
                        directory. base: the branch it merges into (default: worked out from \
                        git, and the reply says how). session: optionally a session you own \
                        that works in it. Changes nothing on disk.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "The worktree's directory (absolute, or relative to yours)." },
                "base": { "type": "string", "description": "Optional: the branch it merges into." },
                "session": { "type": "string", "description": "Optional: a session you own that works in it (name or id)." }
            },
            "required": ["path"]
        }
    })
}

fn request_review_tool() -> Value {
    json!({
        "name": REQUEST_REVIEW_TOOL,
        "title": "Request a review",
        "description": "Have a fresh reviewer session check a commit range instead of reading \
                        the diff yourself. The hub starts it as your child in a new worktree \
                        at head; it reviews read-only, records its verdict (record_review), and \
                        ends its turn with the verdict and findings, which arrive through your \
                        children watch. Then check_reviewed confirms coverage. Review once per \
                        milestone, just before landing, over everything that lands, not per \
                        commit. Asked again on the same base after a review sent the change \
                        back, it is the next round: it checks those findings and the commits \
                        since. A change gets at most 3 rounds; then ask the operator.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "repo": { "type": "string", "description": "Optional: a path inside one of your repos. Default: your directory." },
                "base": { "type": "string", "description": "The commit the range starts after (SHA or ref)." },
                "head": { "type": "string", "description": "The last commit to review (SHA or ref, e.g. a child's branch)." },
                "focus": { "type": "string", "description": "Optional: what the change claims and what to check hardest (the author's report)." },
                "name": { "type": "string", "description": "Optional: the reviewer's name. Default: review-<head>." },
                "extra_round": { "type": "boolean", "description": "Optional: a round past the limit of 3, only after the operator ruled to go on." }
            },
            "required": ["base", "head"]
        }
    })
}

fn check_reviewed_tool() -> Value {
    json!({
        "name": CHECK_REVIEWED_TOOL,
        "title": "Check review coverage",
        "description": "Check that every commit in repo's base..head is covered by a READY \
                        review (directly or through follow-ups; READY_WITH_CHANGES whose \
                        findings are all low or info counts as READY). Answers ok, then each \
                        uncovered commit with why: no review, NOT_READY, READY_WITH_CHANGES \
                        with no READY follow-up, or reviewed only by its author. Use it before \
                        merging or releasing reviewed work.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "repo": { "type": "string", "description": "Optional: a path inside the repo. Default: your directory." },
                "range": { "type": "string", "description": "BASE..HEAD (SHAs or refs)." },
                "patch_equivalent": { "type": "boolean", "description": "Optional: a commit with no review counts if a covered commit has the same patch (a rebase). Default false." }
            },
            "required": ["range"]
        }
    })
}

fn spec_start_tool() -> Value {
    json!({
        "name": SPEC_START_TOOL,
        "title": "Start a spec",
        "description": "Start a spec session for a request: it interviews the operator in the \
                        Specs view, where the spec shows you as its poster. Returns the new \
                        session at once.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "request": { "type": "string", "description": "What the spec is for, in the operator's terms (up to 8000 characters)." },
                "folder": { "type": "string", "description": "Optional: the repo folder the spec session starts in (default: yours)." }
            },
            "required": ["request"]
        }
    })
}

fn spec_ask_tool() -> Value {
    let option = json!({
        "type": "object",
        "properties": {
            "label": { "type": "string", "description": "The option, in a few words." },
            "detail": { "type": "string", "description": "What choosing it means." },
            "effect": { "type": "string", "description": "What the operator will see under it, in a line." }
        },
        "required": ["label", "detail"]
    });
    json!({
        "name": SPEC_ASK_TOOL,
        "title": "Ask spec questions",
        "description": "Ask the operator 1-5 questions about the spec you are writing (only what the \
                        code cannot settle). The first call names the spec and gives the \
                        operator's request. Returns at once: end your turn; the answers arrive as \
                        your next prompt. While a batch is open, call it with only that batch's \
                        question ids to answer a discussion (reply) or change their options. At \
                        most 10 questions over a spec's life.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "First call: the spec's name, a kebab slug." },
                "request": { "type": "string", "description": "First call: the operator's request, verbatim." },
                "questions": {
                    "type": "array",
                    "description": "1-5 questions.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": { "type": "string", "description": "A short id, new for a new batch (q1, q2, ...)." },
                            "theme": { "type": "string", "description": "What it is about, in a few words." },
                            "text": { "type": "string", "description": "The question." },
                            "why": { "type": "string", "description": "Why it matters: what the code cannot settle." },
                            "stakes": { "type": "string", "enum": ["high", "low"] },
                            "options": { "type": "array", "items": option, "description": "2-4 options." },
                            "recommended": { "type": "integer", "description": "The index of the option you recommend." },
                            "reply": { "type": "string", "description": "Optional: your reply to the operator's discussion on this question." }
                        },
                        "required": ["id", "theme", "text", "why", "stakes", "options", "recommended"]
                    }
                }
            },
            "required": ["questions"]
        }
    })
}

fn build_report_tool() -> Value {
    json!({
        "name": BUILD_REPORT_TOOL,
        "title": "Report the build",
        "description": "Only for a session the hub started to build one task of an approved spec: \
                        report once you are done (your work is committed on your branch; the hub \
                        has a reviewer read it and lands it) or blocked (the spec or a criterion \
                        cannot be met as written; the build stops and tells the operator). Then \
                        end your turn. Refused from any other session.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "status": { "type": "string", "enum": ["done", "blocked"] },
                "summary": { "type": "string", "description": "done: the outcome, the branch and commit, each check and its result. blocked: why it cannot be met." }
            },
            "required": ["status", "summary"]
        }
    })
}

fn spec_resume_tool() -> Value {
    json!({
        "name": SPEC_RESUME_TOOL,
        "title": "Resume an orphaned spec",
        "description": "Take over an unapproved spec whose author session is gone: starts a new \
                        author session bound to the spec, carrying the interview so far and the \
                        latest draft review's findings, and returns its name. Refused while the \
                        author runs, or when the spec is approved or withdrawn.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "spec": { "type": "string", "description": "The spec's name or id." }
            },
            "required": ["spec"]
        }
    })
}

fn spec_review_tool() -> Value {
    json!({
        "name": SPEC_REVIEW_TOOL,
        "title": "Report a draft review",
        "description": "Only for a session the hub started to review a ready spec draft, read \
                        only: report once what you found reading the draft against the code. \
                        findings: a command check that already passes on today's code \
                        (already_passes), a manual check a command could do \
                        (manual_could_be_command), a command check that is not runnable as written \
                        (not_runnable), a statement about the code that is wrong \
                        (wrong_fact). Nothing found: verdict no_findings. The operator reads it \
                        beside Approve; it never blocks them. Then end your turn. Refused from \
                        any other session.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "verdict": { "type": "string", "enum": ["findings", "no_findings"] },
                "findings": {
                    "type": "array",
                    "maxItems": 30,
                    "items": {
                        "type": "object",
                        "properties": {
                            "kind": { "type": "string", "enum": ["already_passes", "manual_could_be_command", "not_runnable", "wrong_fact"] },
                            "criterion": { "type": "string", "description": "The draft's criterion id, when it is about one." },
                            "text": { "type": "string", "description": "What is wrong, or what to change." },
                            "evidence": { "type": "string", "description": "The command and its result, or file:line." }
                        },
                        "required": ["kind", "text"]
                    }
                },
                "summary": { "type": "string", "description": "One line: what you read and ran." }
            },
            "required": ["verdict"]
        }
    })
}

fn spec_draft_tool() -> Value {
    let milestones = json!({
        "type": "array",
        "items": {
            "type": "object",
            "properties": {
                "name": { "type": "string" },
                "what": { "type": "string" },
                "risk": { "type": "string", "description": "Optional: why its start waits on the operator (spends money, touches protected paths)." },
                "parts": {
                    "type": "array",
                    "description": "Optional: parts built in parallel, one builder each.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": { "type": "string" },
                            "what": { "type": "string" },
                            "criteria": { "type": "array", "items": { "type": "string" }, "description": "Criterion ids it delivers." },
                            "interfaces": {
                                "type": "object",
                                "description": "Required when the milestone has 2+ parts.",
                                "properties": {
                                    "provides": { "type": "array", "items": { "type": "string" } },
                                    "uses": { "type": "array", "items": { "type": "string" } }
                                }
                            }
                        },
                        "required": ["name", "what", "criteria"]
                    }
                }
            },
            "required": ["name", "what"]
        }
    });
    let interactions = json!({
        "type": "array",
        "items": {
            "type": "object",
            "properties": {
                "what": { "type": "string" },
                "criterion": { "type": "string", "description": "A criterion id, or out." }
            },
            "required": ["what", "criterion"]
        }
    });
    let estimate = json!({
        "type": "object",
        "properties": {
            "sessions": { "type": "integer" },
            "hours": { "type": "number" },
            "cost_usd": { "type": "number" }
        },
        "required": ["sessions", "hours", "cost_usd"]
    });
    json!({
        "name": SPEC_DRAFT_TOOL,
        "title": "Write the spec",
        "description": "Record a new version of the spec you are writing, as structured data the \
                        operator reads and approves in the hub. Every criterion needs a check; a \
                        held-out criterion needs a command check. A milestone may split into \
                        parts built in parallel; each part names the criterion ids it delivers, \
                        and when a milestone has 2+ parts every part gives interfaces (what it \
                        provides to and uses from the others). With a mockup, list every \
                        interaction it shows, each mapped to a criterion id or \"out\". An L draft \
                        needs a criterion with limits: true (two clients, two writers, max sizes) \
                        or a decision whose text starts with \"No limits:\" saying why none apply. \
                        The estimate is an object {sessions, hours, cost_usd}, not text. Refused \
                        once the spec is approved.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "draft": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string", "description": "The spec's title." },
                        "size": { "type": "string", "enum": ["S", "M", "L"] },
                        "outcome": { "type": "string", "description": "What the operator sees when it is done." },
                        "background": { "type": "string" },
                        "scope_in": { "type": "array", "items": { "type": "string" } },
                        "scope_out": { "type": "array", "items": { "type": "string" } },
                        "criteria": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "id": { "type": "string", "description": "C1, C2, ..." },
                                    "text": { "type": "string" },
                                    "check": {
                                        "type": "object",
                                        "properties": {
                                            "kind": { "type": "string", "enum": ["command", "manual"] },
                                            "how": { "type": "string" }
                                        },
                                        "required": ["kind", "how"]
                                    },
                                    "visibility": { "type": "string", "enum": ["visible", "held-out"] },
                                    "milestone": { "type": "string" },
                                    "limits": { "type": "boolean", "description": "It states the limits: two clients, two writers, max sizes." }
                                },
                                "required": ["id", "text", "check", "visibility"]
                            }
                        },
                        "decisions": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "text": { "type": "string" },
                                    "source": { "type": "string", "description": "operator (which answer), code, or you." }
                                },
                                "required": ["text", "source"]
                            }
                        },
                        "milestones": milestones,
                        "mockup": { "type": "string", "description": "Optional: where the mockup is (path or URL); then interactions is required." },
                        "interactions": interactions,
                        "estimate": estimate
                    },
                    "required": ["name", "size", "outcome", "criteria"]
                }
            },
            "required": ["draft"]
        }
    })
}

fn label_args(
    args: &Value,
) -> Result<(crate::labels::Change, Option<crate::labels::Cond>), String> {
    let set = args
        .get("set")
        .and_then(Value::as_object)
        .ok_or("give set: an object of key to value (null removes it)")?;
    let mut change = crate::labels::Change::new();
    for (key, value) in set {
        let value = match value {
            Value::Null => None,
            Value::String(v) if v.is_empty() => None,
            Value::String(v) => Some(v.clone()),
            other => Some(other.to_string()),
        };
        change.insert(key.clone(), value);
    }
    if change.is_empty() {
        return Err("set names no label".into());
    }
    let cond = match (
        args.get("if").and_then(Value::as_str),
        args.get("if_unset").and_then(Value::as_bool) == Some(true),
    ) {
        (Some(_), true) => return Err("give if or if_unset, not both".into()),
        (Some(value), false) => Some(crate::labels::Cond::Is(value.to_owned())),
        (None, true) => Some(crate::labels::Cond::Unset),
        (None, false) => None,
    };
    Ok((change, cond))
}

fn end_mode(raw: &str) -> Result<EndMode, String> {
    match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
        "" | "graceful" => Ok(EndMode::Graceful),
        "at_rest" => Ok(EndMode::AtRest),
        "force" => Err(crate::hub::FORCE_REFUSED.to_owned()),
        other => Err(format!("unknown mode {other:?}: graceful or at_rest")),
    }
}

fn text_result(text: impl Into<String>, error: bool) -> Value {
    json!({ "content": [{ "type": "text", "text": text.into() }], "isError": error })
}

pub fn answer(message: &Value, host: &dyn Host) -> Option<Value> {
    let id = message.get("id").filter(|id| !id.is_null())?.clone();
    let method = message.get("method").and_then(Value::as_str).unwrap_or("");
    let params = message.get("params").unwrap_or(&Value::Null);
    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(PROTOCOL),
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": { "name": SERVER_NAME, "version": env!("CARGO_PKG_VERSION") },
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": [
                tool(),
                ask_tool(),
                handoff_tool(),
                list_tool(),
                message_tool(),
                start_tool(),
                status_tool(),
                end_tool(),
                replace_tool(),
                queued_tool(),
                cancel_tool(),
                give_tool(),
                label_tool(),
                ruling_tool(),
                state_tool(),
                watch_tool(),
                unwatch_tool(),
                lease_tool(),
                record_review_tool(),
                request_review_tool(),
                check_reviewed_tool(),
                adopt_tool(),
                spec_start_tool(),
                spec_ask_tool(),
                spec_draft_tool(),
                build_report_tool(),
                spec_review_tool(),
                spec_resume_tool(),
            ] })),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str);
            let args = params.get("arguments").unwrap_or(&Value::Null);
            let arg = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default();
            if let Some(why) = name.and_then(|n| host.fenced(n, args)) {
                Ok(text_result(format!("Refused: {why}"), true))
            } else if name == Some(HANDOFF_TOOL) {
                let given = |key: &str| Some(arg(key)).filter(|v| !v.trim().is_empty());
                let chars = arg("prompt").trim().chars().count();
                Ok(if chars == 0 {
                    text_result("Give the new session's whole prompt.", true)
                } else if chars > HANDOFF_PROMPT_MAX {
                    text_result(
                        format!(
                            "Not handed off: the prompt is {chars} characters, at most \
                             {HANDOFF_PROMPT_MAX}. Keep the goal and what only you know; the hub \
                             appends your rulings, saved state, plan, and watches, and the new \
                             session reads the repo and its tools itself."
                        ),
                        true,
                    )
                } else {
                    match host.handoff(arg("prompt"), given("name"), given("reason")) {
                        Ok(said) => text_result(said, false),
                        Err(why) => text_result(format!("Not handed off: {why}"), true),
                    }
                })
            } else if name == Some(LIST_TOOL) {
                let mine = args.get("mine").and_then(Value::as_bool) == Some(true);
                Ok(text_result(host.list_sessions(mine), false))
            } else if name == Some(START_TOOL) {
                let given = |v: Option<&Value>, key: &str| {
                    v.and_then(|v| v.get(key))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(str::to_owned)
                };
                let start = StartArgs {
                    name: arg("name").to_owned(),
                    prompt: arg("prompt").to_owned(),
                    folder: given(Some(args), "folder"),
                    worktree: given(args.get("worktree"), "task")
                        .map(|task| (task, given(args.get("worktree"), "base"))),
                    model: given(Some(args), "model"),
                    machine: given(Some(args), "machine"),
                    account: given(Some(args), "account"),
                    top_level: args.get("top_level").and_then(Value::as_bool) == Some(true),
                    workspace: given(Some(args), "workspace"),
                };
                Ok(
                    if start.name.trim().is_empty() || start.prompt.trim().is_empty() {
                        text_result("Give the new session a name and its whole prompt.", true)
                    } else {
                        match host.start_session(&start) {
                            Ok(said) => text_result(said, false),
                            Err(why) => text_result(format!("Not started: {why}"), true),
                        }
                    },
                )
            } else if name == Some(STATUS_TOOL) {
                Ok(match host.session_status(arg("to")) {
                    Ok(said) => text_result(said, false),
                    Err(why) => text_result(format!("No status: {why}"), true),
                })
            } else if name == Some(MESSAGE_TOOL) {
                let priority = args.get("priority").and_then(Value::as_bool) == Some(true);
                let topic = Some(arg("topic")).filter(|v| !v.trim().is_empty());
                let text = if args.get("fyi").and_then(Value::as_bool) == Some(true) {
                    format!("{}\n\n{}", crate::holds::FYI_LINE, arg("text").trim_start())
                } else {
                    arg("text").to_owned()
                };
                Ok(match host.message(arg("to"), &text, priority, topic) {
                    Ok(said) => text_result(said, false),
                    Err(why) => text_result(format!("Not sent: {why}"), true),
                })
            } else if name == Some(END_TOOL) {
                let given = |key: &str| Some(arg(key)).filter(|v| !v.trim().is_empty());
                let wait = args
                    .get("wait_minutes")
                    .and_then(Value::as_u64)
                    .map(|m| u32::try_from(m).unwrap_or(u32::MAX));
                let dry_run = args.get("dry_run").and_then(Value::as_bool) == Some(true);
                let close: Result<Option<crate::close::CloseChoices>, String> = args
                    .get("close")
                    .filter(|c| !c.is_null())
                    .map(|c| serde_json::from_value(c.clone()).map_err(|e| format!("close: {e}")))
                    .transpose();
                Ok(match (end_mode(arg("mode")), close) {
                    (Err(why), _) | (_, Err(why)) => text_result(format!("Not ended: {why}"), true),
                    (Ok(mode), Ok(close)) => {
                        match host.end_session(
                            arg("to"),
                            mode,
                            given("final_prompt"),
                            wait,
                            close,
                            dry_run,
                        ) {
                            Ok(said) => text_result(said, false),
                            Err(why) => text_result(format!("Not ended: {why}"), true),
                        }
                    }
                })
            } else if name == Some(REPLACE_TOOL) {
                let given = |v: Option<&Value>, key: &str| {
                    v.and_then(|v| v.get(key))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(str::to_owned)
                };
                let replace = ReplaceArgs {
                    to: arg("to").to_owned(),
                    name: arg("name").to_owned(),
                    model: given(Some(args), "model"),
                    prompt: arg("prompt").to_owned(),
                    final_prompt: arg("final_prompt").to_owned(),
                    folder: given(Some(args), "folder"),
                    worktree: given(args.get("worktree"), "task")
                        .map(|task| (task, given(args.get("worktree"), "base"))),
                    wait_minutes: args
                        .get("wait_minutes")
                        .and_then(Value::as_u64)
                        .map(|m| u32::try_from(m).unwrap_or(u32::MAX)),
                    session: given(Some(args), "session"),
                };
                Ok(
                    if replace.name.trim().is_empty() || replace.prompt.trim().is_empty() {
                        text_result("Give the new session a name and its whole prompt.", true)
                    } else {
                        match host.replace_session(&replace) {
                            Ok(said) => text_result(said, false),
                            Err(why) => text_result(format!("Not replaced: {why}"), true),
                        }
                    },
                )
            } else if name == Some(QUEUED_TOOL) {
                let to = Some(arg("to")).filter(|v| !v.trim().is_empty());
                Ok(match host.queued_messages(to) {
                    Ok(said) => text_result(said, false),
                    Err(why) => text_result(format!("No list: {why}"), true),
                })
            } else if name == Some(CANCEL_TOOL) {
                let item = Some(arg("item")).filter(|v| !v.trim().is_empty());
                Ok(match host.cancel_message(arg("to"), item) {
                    Ok(said) => text_result(said, false),
                    Err(why) => text_result(format!("Not cancelled: {why}"), true),
                })
            } else if name == Some(LABEL_TOOL) {
                let to = Some(arg("to")).filter(|v| !v.trim().is_empty());
                Ok(match label_args(args) {
                    Err(why) => text_result(format!("Not labelled: {why}"), true),
                    Ok((change, cond)) => match host.label(to, &change, cond.as_ref()) {
                        Ok(said) => text_result(said, false),
                        Err(why) => text_result(format!("Not labelled: {why}"), true),
                    },
                })
            } else if name == Some(RULING_TOOL) {
                let given = |key: &str| Some(arg(key).trim()).filter(|v| !v.is_empty());
                Ok(
                    match ruling_action(&given).and_then(|a| host.record_ruling(a)) {
                        Ok(said) => text_result(said, false),
                        Err(why) => text_result(format!("Not recorded: {why}"), true),
                    },
                )
            } else if name == Some(STATE_TOOL) {
                let text = Some(arg("text")).filter(|v| !v.trim().is_empty());
                let history = args
                    .get("history")
                    .and_then(Value::as_u64)
                    .map(|n| usize::try_from(n).unwrap_or(usize::MAX));
                Ok(match host.save_state(text, history) {
                    Ok(said) => text_result(said, false),
                    Err(why) => text_result(format!("Not saved: {why}"), true),
                })
            } else if name == Some(WATCH_TOOL) {
                let secs = |key: &str| {
                    args.get(key)
                        .and_then(Value::as_u64)
                        .map(|w| u32::try_from(w).unwrap_or(u32::MAX))
                };
                let given = |key: &str| Some(arg(key).trim()).filter(|v| !v.is_empty());
                if let Some(id) = given("id") {
                    let extra = [
                        "filter",
                        "at",
                        "every",
                        "window_secs",
                        "pace_secs",
                        "check",
                        "check_on",
                    ]
                    .iter()
                    .any(|k| args.get(*k).is_some_and(|v| !v.is_null() && v != ""));
                    Ok(if extra {
                        text_result(
                            "Not edited: with id, give only prompt (unwatch and arm again to \
                             change the rest)",
                            true,
                        )
                    } else {
                        match host.edit_watch(id, arg("prompt")) {
                            Ok(said) => text_result(said, false),
                            Err(why) => text_result(format!("Not edited: {why}"), true),
                        }
                    })
                } else {
                    Ok(
                        match host.watch(crate::watch::NewWatch {
                            filter: arg("filter").to_owned(),
                            prompt: arg("prompt").to_owned(),
                            window_secs: secs("window_secs"),
                            pace_secs: secs("pace_secs"),
                            at: given("at").map(str::to_owned),
                            every: given("every").map(str::to_owned),
                            check: given("check").map(str::to_owned),
                            check_on: given("check_on").map(str::to_owned),
                            ..crate::watch::NewWatch::default()
                        }) {
                            Ok(said) => text_result(said, false),
                            Err(why) => text_result(format!("Not watching: {why}"), true),
                        },
                    )
                }
            } else if name == Some(LEASE_TOOL) {
                let text = |key: &str| {
                    Some(arg(key).trim())
                        .filter(|v| !v.is_empty())
                        .map(str::to_owned)
                };
                let number = |key: &str| {
                    args.get(key)
                        .and_then(Value::as_u64)
                        .map(|n| u32::try_from(n).unwrap_or(u32::MAX))
                };
                let lease = LeaseArgs {
                    action: arg("action").trim().to_ascii_lowercase(),
                    resource: text("resource"),
                    mode: text("mode"),
                    ttl_secs: number("ttl_secs"),
                    wait_secs: number("wait_secs"),
                    note: text("note"),
                    lease: text("lease"),
                };
                Ok(match host.lease(&lease) {
                    Ok(said) => text_result(said, false),
                    Err(why) => text_result(format!("No lease: {why}"), true),
                })
            } else if name == Some(RECORD_REVIEW_TOOL) {
                let input: Result<crate::hub::reviews::ReviewInput, _> =
                    serde_json::from_value(args.clone());
                Ok(match input {
                    Err(e) => text_result(format!("Not recorded: {e}"), true),
                    Ok(input) => match host.record_review(&input) {
                        Ok(said) => text_result(said, false),
                        Err(why) => text_result(format!("Not recorded: {why}"), true),
                    },
                })
            } else if name == Some(REQUEST_REVIEW_TOOL) {
                let request: Result<crate::hub::reviews::ReviewRequest, _> =
                    serde_json::from_value(args.clone());
                Ok(match request {
                    Err(e) => text_result(format!("No reviewer started: {e}"), true),
                    Ok(request) => match host.request_review(&request) {
                        Ok(said) => text_result(said, false),
                        Err(why) => text_result(format!("No reviewer started: {why}"), true),
                    },
                })
            } else if name == Some(ADOPT_TOOL) {
                let given = |key: &str| {
                    Some(arg(key).trim())
                        .filter(|v| !v.is_empty())
                        .map(str::to_owned)
                };
                let adopt = crate::hub::changes::Adopt {
                    path: arg("path").to_owned(),
                    base: given("base"),
                    session: given("session"),
                };
                Ok(match host.adopt_worktree(&adopt) {
                    Ok(said) => text_result(said, false),
                    Err(why) => text_result(format!("Not adopted: {why}"), true),
                })
            } else if name == Some(SPEC_START_TOOL) {
                Ok(match host.spec_start(args) {
                    Ok(said) => text_result(said, false),
                    Err(why) => text_result(format!("Not started: {why}"), true),
                })
            } else if name == Some(SPEC_ASK_TOOL) {
                Ok(match host.spec_ask(args) {
                    Ok(said) => text_result(said, false),
                    Err(why) => text_result(format!("Not asked: {why}"), true),
                })
            } else if name == Some(SPEC_DRAFT_TOOL) {
                Ok(match host.spec_draft(args) {
                    Ok(said) => text_result(said, false),
                    Err(why) => text_result(format!("Not recorded: {why}"), true),
                })
            } else if name == Some(BUILD_REPORT_TOOL) {
                Ok(match host.build_report(args) {
                    Ok(said) => text_result(said, false),
                    Err(why) => text_result(format!("Not recorded: {why}"), true),
                })
            } else if name == Some(SPEC_RESUME_TOOL) {
                Ok(match host.spec_resume(args) {
                    Ok(said) => text_result(said, false),
                    Err(why) => text_result(format!("Not resumed: {why}"), true),
                })
            } else if name == Some(SPEC_REVIEW_TOOL) {
                Ok(match host.spec_review(args) {
                    Ok(said) => text_result(said, false),
                    Err(why) => text_result(format!("Not recorded: {why}"), true),
                })
            } else if name == Some(CHECK_REVIEWED_TOOL) {
                let twins = args.get("patch_equivalent").and_then(Value::as_bool) == Some(true);
                Ok(
                    match host.check_reviewed(arg("repo"), arg("range"), twins) {
                        Ok(said) => text_result(said, false),
                        Err(why) => text_result(format!("Not checked: {why}"), true),
                    },
                )
            } else if name == Some(UNWATCH_TOOL) {
                Ok(match host.unwatch(arg("id")) {
                    Ok(said) => text_result(said, false),
                    Err(why) => text_result(format!("Not removed: {why}"), true),
                })
            } else if name == Some(GIVE_TOOL) {
                Ok(match host.give_session(arg("to"), arg("owner")) {
                    Ok(said) => text_result(said, false),
                    Err(why) => text_result(format!("Not given: {why}"), true),
                })
            } else if let (Some(ASK_TOOL), Some(why)) = (name, super::ask::ask_problem(args)) {
                Ok(text_result(format!("Not asked: {why}."), true))
            } else if name == Some(ASK_TOOL) {
                host.declared(ASK_TOOL, args);
                Ok(json!({
                    "content": [{ "type": "text", "text": "The operator sees your ask. End your turn now; their reply arrives as your next prompt." }],
                    "isError": false,
                }))
            } else if name == Some(TOOL) {
                host.declared(TOOL, args);
                let items = params
                    .get("arguments")
                    .and_then(|a| a.get("items"))
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                Ok(json!({
                    "content": [{ "type": "text", "text": format!("Recorded {items} steps.") }],
                    "isError": false,
                }))
            } else {
                Err((-32602, "unknown tool"))
            }
        }
        _ => Err((-32601, "method not found")),
    };
    Some(match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err((code, text)) => {
            json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": text } })
        }
    })
}

pub fn answer_body(body: &Value, host: &dyn Host) -> Option<Value> {
    match body {
        Value::Array(batch) => {
            let answers: Vec<Value> = batch.iter().filter_map(|m| answer(m, host)).collect();
            (!answers.is_empty()).then_some(Value::Array(answers))
        }
        one => answer(one, host),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct OneOther;

    impl Host for OneOther {
        fn list_sessions(&self, mine: bool) -> String {
            if mine {
                "You started no session.".to_owned()
            } else {
                "claude 4 (id s4) [claude] in /r: working".to_owned()
            }
        }
        fn start_session(&self, args: &StartArgs) -> Result<String, String> {
            if args.folder.as_deref() == Some("/elsewhere") {
                Err("folder /elsewhere is not part of workspace w".to_owned())
            } else {
                Ok(format!(
                    "Started {} ({:?}, {:?})",
                    args.name, args.worktree, args.model
                ))
            }
        }
        fn session_status(&self, to: &str) -> Result<String, String> {
            if to == "claude 4" {
                Ok("state: working".to_owned())
            } else {
                Err(format!("no session matches {to:?}"))
            }
        }
        fn message(
            &self,
            to: &str,
            text: &str,
            priority: bool,
            topic: Option<&str>,
        ) -> Result<String, String> {
            if let Some(topic) = topic {
                return Ok(format!(
                    "Replaced your unread message on topic {topic} for {to}"
                ));
            }
            if to == "claude 4" {
                Ok(format!(
                    "{} claude 4: {text}",
                    if priority {
                        "Queued as priority for"
                    } else {
                        "Delivered to"
                    }
                ))
            } else {
                Err(format!("no session matches {to:?}"))
            }
        }
        fn end_session(
            &self,
            to: &str,
            mode: EndMode,
            final_prompt: Option<&str>,
            wait_minutes: Option<u32>,
            _close: Option<crate::close::CloseChoices>,
            _dry_run: bool,
        ) -> Result<String, String> {
            if to == "claude 4" {
                Ok(format!(
                    "Ending {to} ({}, {final_prompt:?}, {wait_minutes:?})",
                    mode.as_str()
                ))
            } else {
                Err(format!("no session matches {to:?}"))
            }
        }
        fn replace_session(&self, args: &ReplaceArgs) -> Result<String, String> {
            Ok(format!(
                "Replacing {} with {} ({:?}, {:?})",
                args.to, args.name, args.model, args.worktree
            ))
        }
        fn queued_messages(&self, to: Option<&str>) -> Result<String, String> {
            Ok(match to {
                Some(to) => format!("None of your messages wait for {to}."),
                None => "None of your messages wait in any session's queue.".to_owned(),
            })
        }
        fn cancel_message(&self, to: &str, item: Option<&str>) -> Result<String, String> {
            Ok(format!("Cancelled {} for {to}", item.unwrap_or("all")))
        }
        fn give_session(&self, to: &str, new_owner: &str) -> Result<String, String> {
            Ok(format!("{to} is now {new_owner}'s"))
        }
        fn lease(&self, args: &LeaseArgs) -> Result<String, String> {
            Ok(format!("{} {:?}", args.action, args.resource))
        }
        fn request_review(
            &self,
            request: &crate::hub::reviews::ReviewRequest,
        ) -> Result<String, String> {
            Ok(format!("Reviewer on {}..{}", request.base, request.head))
        }
        fn record_review(
            &self,
            input: &crate::hub::reviews::ReviewInput,
        ) -> Result<String, String> {
            Ok(format!("Recorded {}", input.verdict))
        }
        fn check_reviewed(
            &self,
            repo: &str,
            range: &str,
            _patch_equivalent: bool,
        ) -> Result<String, String> {
            Ok(format!("ok {repo} {range}"))
        }
        fn adopt_worktree(&self, adopt: &crate::hub::changes::Adopt) -> Result<String, String> {
            Ok(format!("Tracking {}", adopt.path))
        }
        fn label(
            &self,
            to: Option<&str>,
            change: &crate::labels::Change,
            cond: Option<&crate::labels::Cond>,
        ) -> Result<String, String> {
            Ok(format!("{to:?} {change:?} {cond:?}"))
        }
        fn record_ruling(&self, action: crate::rulings::RulingAction) -> Result<String, String> {
            Ok(format!("{action:?}"))
        }
        fn save_state(&self, text: Option<&str>, history: Option<usize>) -> Result<String, String> {
            Ok(format!("{text:?} {history:?}"))
        }
        fn watch(&self, new: crate::watch::NewWatch) -> Result<String, String> {
            Ok(format!(
                "{} / {} / {:?} / {:?}",
                new.filter, new.prompt, new.window_secs, new.pace_secs
            ))
        }
        fn edit_watch(&self, id: &str, prompt: &str) -> Result<String, String> {
            Ok(format!("edited {id}: {prompt}"))
        }
        fn unwatch(&self, id: &str) -> Result<String, String> {
            Ok(format!("unwatched {id}"))
        }
        fn handoff(
            &self,
            prompt: &str,
            name: Option<&str>,
            _reason: Option<&str>,
        ) -> Result<String, String> {
            if prompt.contains('\0') {
                Err("the prompt holds a NUL byte".to_owned())
            } else {
                Ok(format!("Kept as h1 ({})", name.unwrap_or("unnamed")))
            }
        }
    }

    fn answer(message: &Value) -> Option<Value> {
        super::answer(message, &OneOther)
    }

    #[test]
    fn the_acting_tools_go_through_the_host() {
        let call = |name: &str, args: Value| {
            answer(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": name, "arguments": args}}))
            .unwrap()["result"]
                .clone()
        };
        let listed = call(LIST_TOOL, json!({}));
        assert_eq!(
            listed["content"][0]["text"],
            "claude 4 (id s4) [claude] in /r: working"
        );
        assert_eq!(
            call(LIST_TOOL, json!({"mine": true}))["content"][0]["text"],
            "You started no session."
        );
        let started = call(
            START_TOOL,
            json!({"name": "docs", "prompt": "Goal: ...", "worktree": {"task": "docs-fix"}, "model": "sonnet"}),
        );
        assert_eq!(started["isError"], false);
        assert_eq!(
            started["content"][0]["text"],
            "Started docs (Some((\"docs-fix\", None)), Some(\"sonnet\"))"
        );
        assert_eq!(
            call(START_TOOL, json!({"name": "docs", "prompt": " "}))["isError"],
            true
        );
        let outside = call(
            START_TOOL,
            json!({"name": "x", "prompt": "p", "folder": "/elsewhere"}),
        );
        assert_eq!(outside["isError"], true);
        assert!(
            outside["content"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("Not started: folder /elsewhere")
        );
        assert_eq!(
            call(STATUS_TOOL, json!({"to": "claude 4"}))["content"][0]["text"],
            "state: working"
        );
        assert_eq!(call(STATUS_TOOL, json!({"to": "nobody"}))["isError"], true);
        let sent = call(MESSAGE_TOOL, json!({"to": "claude 4", "text": "rebased"}));
        assert_eq!(sent["isError"], false);
        assert_eq!(sent["content"][0]["text"], "Delivered to claude 4: rebased");
        let refused = call(MESSAGE_TOOL, json!({"to": "nobody", "text": "x"}));
        assert_eq!(refused["isError"], true);
        assert!(
            refused["content"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("Not sent: ")
        );
        let kept = call(HANDOFF_TOOL, json!({"prompt": "Goal: ...", "name": "docs"}));
        assert_eq!(kept["isError"], false);
        assert_eq!(kept["content"][0]["text"], "Kept as h1 (docs)");
        assert_eq!(call(HANDOFF_TOOL, json!({"prompt": " "}))["isError"], true);
        assert_eq!(
            call(
                MESSAGE_TOOL,
                json!({"to": "claude 4", "text": "stop", "priority": true})
            )["content"][0]["text"],
            "Queued as priority for claude 4: stop"
        );
        assert_eq!(
            call(
                END_TOOL,
                json!({"to": "claude 4", "final_prompt": "wrap up", "wait_minutes": 5})
            )["content"][0]["text"],
            "Ending claude 4 (graceful, Some(\"wrap up\"), Some(5))"
        );
        assert_eq!(
            call(END_TOOL, json!({"to": "claude 4", "mode": "at_rest"}))["content"][0]["text"],
            "Ending claude 4 (at_rest, None, None)"
        );
        let forced = call(END_TOOL, json!({"to": "claude 4", "mode": "force"}));
        assert_eq!(forced["isError"], true);
        assert_eq!(
            forced["content"][0]["text"],
            "Not ended: force is operator only (pane menu or fw hub kill)"
        );
        assert_eq!(
            call(END_TOOL, json!({"to": "x", "mode": "soon"}))["isError"],
            true
        );
        assert_eq!(
            call(
                REPLACE_TOOL,
                json!({"to": "claude 4", "name": "w2", "prompt": "Goal", "final_prompt": "stop",
                       "model": "sonnet", "worktree": {"task": "t"}})
            )["content"][0]["text"],
            "Replacing claude 4 with w2 (Some(\"sonnet\"), Some((\"t\", None)))"
        );
        assert_eq!(
            call(
                REPLACE_TOOL,
                json!({"to": "claude 4", "name": " ", "prompt": "Goal"})
            )["isError"],
            true
        );
        assert_eq!(
            call(QUEUED_TOOL, json!({"to": "claude 4"}))["content"][0]["text"],
            "None of your messages wait for claude 4."
        );
        assert_eq!(
            call(CANCEL_TOOL, json!({"to": "claude 4"}))["content"][0]["text"],
            "Cancelled all for claude 4"
        );
        assert_eq!(
            call(CANCEL_TOOL, json!({"to": "claude 4", "item": "abcd"}))["content"][0]["text"],
            "Cancelled abcd for claude 4"
        );
        assert_eq!(
            call(GIVE_TOOL, json!({"to": "w", "owner": "lead 2"}))["content"][0]["text"],
            "w is now lead 2's"
        );
        let failed = call(HANDOFF_TOOL, json!({"prompt": "a\u{0}b"}));
        assert_eq!(failed["isError"], true);
        assert_eq!(
            failed["content"][0]["text"],
            "Not handed off: the prompt holds a NUL byte"
        );
    }

    #[test]
    fn the_handshake_lists_one_tool_and_takes_its_call() {
        let init = answer(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2025-03-26", "capabilities": {}}}))
        .unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(init["result"]["serverInfo"]["name"], SERVER_NAME);
        assert_eq!(
            answer(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"})),
            None
        );
        let labelled = answer(&json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call",
            "params": {"name": LABEL_TOOL, "arguments": {"set": {"team": "web", "old": null}, "if_unset": true}}}))
        .unwrap();
        assert_eq!(
            labelled["result"]["content"][0]["text"],
            "None {\"old\": None, \"team\": Some(\"web\")} Some(Unset)"
        );
        let refused = answer(&json!({"jsonrpc": "2.0", "id": 10, "method": "tools/call",
            "params": {"name": LABEL_TOOL, "arguments": {"set": {}}}}))
        .unwrap();
        assert_eq!(refused["result"]["isError"], true);
        let list = answer(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})).unwrap();
        assert_eq!(list["result"]["tools"][0]["name"], TOOL);
        assert_eq!(list["result"]["tools"][1]["name"], ASK_TOOL);
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names, TOOLS,
            "every tool the server offers is in TOOLS, which the allow list is built from"
        );
        let spec = answer(&json!({"jsonrpc": "2.0", "id": 11, "method": "tools/call",
            "params": {"name": SPEC_ASK_TOOL, "arguments": {"questions": []}}}))
        .unwrap();
        assert_eq!(spec["result"]["isError"], true);
        let asked = answer(&json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call",
            "params": {"name": ASK_TOOL, "arguments": {"kind": "run", "text": "Run it", "command": "sudo true"}}}))
        .unwrap();
        assert_eq!(asked["result"]["isError"], false);
        let call = answer(&json!({"jsonrpc": "2.0", "id": "a", "method": "tools/call",
            "params": {"name": TOOL, "arguments": {"items": [{"title": "x", "status": "pending"}]}}}))
        .unwrap();
        assert_eq!(call["result"]["isError"], false);
        assert_eq!(call["id"], "a");
        let unknown = answer(&json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"name": "other"}}))
        .unwrap();
        assert_eq!(unknown["error"]["code"], -32602);
    }

    #[test]
    fn the_nudge_names_the_tool_claude_code_sees() {
        assert!(NUDGE.contains(crate::telemetry::claude::PROGRESS_TOOL));
        assert!(NUDGE.contains(crate::reports::ARTIFACTS_ENV));
        assert!(NUDGE.contains(crate::telemetry::claude::ASK_TOOL));
        assert!(NUDGE.contains(crate::telemetry::claude::HANDOFF_TOOL));
        assert!(NUDGE.contains(crate::telemetry::claude::START_TOOL));
        assert!(NUDGE.contains(crate::telemetry::claude::END_TOOL));
        assert!(NUDGE.contains(crate::telemetry::claude::REPLACE_TOOL));
        for (claude, ours) in [
            (crate::telemetry::claude::HANDOFF_TOOL, HANDOFF_TOOL),
            (crate::telemetry::claude::LIST_TOOL, LIST_TOOL),
            (crate::telemetry::claude::MESSAGE_TOOL, MESSAGE_TOOL),
            (crate::telemetry::claude::START_TOOL, START_TOOL),
            (crate::telemetry::claude::STATUS_TOOL, STATUS_TOOL),
            (crate::telemetry::claude::END_TOOL, END_TOOL),
            (crate::telemetry::claude::REPLACE_TOOL, REPLACE_TOOL),
            (crate::telemetry::claude::QUEUED_TOOL, QUEUED_TOOL),
            (crate::telemetry::claude::CANCEL_TOOL, CANCEL_TOOL),
            (crate::telemetry::claude::GIVE_TOOL, GIVE_TOOL),
        ] {
            assert_eq!(claude, format!("mcp__{SERVER_NAME}__{ours}"));
        }
        assert_eq!(
            crate::telemetry::claude::ASK_TOOL,
            format!("mcp__{SERVER_NAME}__{ASK_TOOL}")
        );
        assert_eq!(
            crate::telemetry::claude::PROGRESS_TOOL,
            format!("mcp__{SERVER_NAME}__{TOOL}")
        );
    }

    fn ruling_from(
        args: &[(&'static str, &'static str)],
    ) -> Result<crate::rulings::RulingAction, String> {
        let given = |name: &str| args.iter().find(|(k, _)| *k == name).map(|(_, v)| *v);
        ruling_action(&given)
    }

    #[test]
    fn record_ruling_refuses_enforcement_arguments_out_of_place() {
        let cases: [(&[(&str, &str)], &str); 4] = [
            (
                &[("text", "x"), ("pointer", "scripts/guard.sh")],
                "pointer goes with enforced_by",
            ),
            (
                &[("link", "r1"), ("pointer", "scripts/guard.sh")],
                "pointer goes with enforced_by",
            ),
            (
                &[("enforced_by", "hook")],
                "enforced_by goes with text or link",
            ),
            (
                &[("retire", "r1"), ("enforced_by", "judgment")],
                "retire takes no enforced_by or pointer: to change what enforces a ruling, link it",
            ),
        ];
        for (args, why) in cases {
            assert_eq!(ruling_from(args).unwrap_err(), why, "{args:?}");
        }
        assert!(matches!(
            ruling_from(&[("retire", "r1")]),
            Ok(crate::rulings::RulingAction::Retire(which)) if which == "r1"
        ));
        assert_eq!(
            ruling_from(&[("text", "x"), ("retire", "r1")]).unwrap_err(),
            "give one of text, retire, or link"
        );
    }

    #[test]
    fn record_ruling_takes_a_scope_only_with_text() {
        let once = |args| match ruling_from(args) {
            Ok(crate::rulings::RulingAction::Record(new)) => Ok(new.once),
            Ok(other) => panic!("{other:?}"),
            Err(why) => Err(why),
        };
        assert_eq!(once(&[("text", "x")]), Ok(false));
        assert_eq!(once(&[("text", "x"), ("scope", "once")]), Ok(true));
        assert_eq!(once(&[("text", "x"), ("scope", "passes_on")]), Ok(false));
        assert!(once(&[("text", "x"), ("scope", "forever")]).is_err());
        assert_eq!(
            ruling_from(&[("retire", "r1"), ("scope", "once")]).unwrap_err(),
            "scope goes with text"
        );
    }
}
