"use strict";

window.FwHubAgents = (() => {
  const claude = {
    kind: "claude",
    label: "Claude",
    product: "Claude Code",
    icon: "claude",
    models: ["opus", "sonnet", "haiku", "fable", "claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5", "claude-fable-5-1"],
    accounts: true,
    update: "claude update",
    options: [
      {
        key: "permission_mode",
        id: "agent-mode",
        label: "Permissions",
        choices: [
          ["", "CLI default"],
          ["manual", "manual: ask before edits and commands"],
          ["acceptEdits", "acceptEdits: edits without asking"],
          ["plan", "plan: read and plan, change nothing"],
          ["auto", "auto: a classifier approves safe actions"],
          ["dontAsk", "dontAsk: deny whatever would ask"],
          ["bypassPermissions", "bypassPermissions: no checks at all"],
        ],
      },
    ],
    unchecked: (launch) => launch.permission_mode === "bypassPermissions",
    uncheckedText: "This template runs Claude with bypassPermissions: every tool -- shell commands, file edits, network -- runs without asking.",
    warning: (launch) => (launch.permission_mode === "bypassPermissions"
      ? "Bypass permissions: the agent runs every tool -- shell commands, file edits, network -- without asking. Use it only where a mistake costs nothing (a throwaway worktree or container)."
      : ""),
    fanout: {
      models: ["opus", "sonnet", "haiku", "fable", "claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5"],
      candidates: ["opus", "sonnet"],
      options: [
        {
          key: "permission_mode",
          label: "Claude permission mode",
          choices: [
            ["", "CLI default (asks)"],
            ["acceptEdits", "acceptEdits: edits without asking"],
            ["auto", "auto: a classifier approves safe actions"],
            ["dontAsk", "dontAsk: deny whatever would ask"],
            ["bypassPermissions", "bypassPermissions: no checks at all"],
          ],
        },
      ],
      warning: (launch) => (launch.permission_mode === "bypassPermissions"
        ? "bypassPermissions: every Claude agent runs every tool (shell, edits, network) without asking."
        : ""),
    },
    replies: { bullet: /^[●⏺] (?=\S)/, tool: /^[●⏺] [A-Za-z][\w:.-]*(?: - [^(]*)?\(/ },
    rules: {
      field: "Rule",
      placeholder: "Bash(cargo test -p app *)",
      empty: "Write a rule: Tool or Tool(specifier).",
      confirmUser: true,
      files: [
        ["local", "local .claude/settings.local.json (yours)"],
        ["project", "project .claude/settings.json (shared)"],
        ["user", "user ~/.claude/settings.json (every project)"],
      ],
      text: (candidate) => candidate.rule,
      body: (rules) => ({ rules }),
    },
  };

  const codex = {
    kind: "codex",
    label: "Codex",
    product: "Codex",
    icon: "codex",
    models: ["gpt-6.3-astra", "gpt-6.2-sol", "gpt-6.1-terra", "gpt-6-luna"],
    accounts: false,
    update: "codex update",
    estimatesCost: true,
    noEndsTurn: true,
    options: [
      {
        key: "approval",
        id: "agent-approval",
        label: "Approval",
        choices: [
          ["", "CLI default"],
          ["on-request", "on-request: the model decides when to ask"],
          ["never", "never: never ask"],
        ],
      },
      {
        key: "sandbox",
        id: "agent-sandbox",
        label: "Sandbox",
        choices: [
          ["", "CLI default"],
          ["read-only", "read-only"],
          ["workspace-write", "workspace-write"],
          ["danger-full-access", "danger-full-access: no sandbox"],
        ],
      },
    ],
    unchecked: (launch) => launch.approval === "never" && launch.sandbox === "danger-full-access",
    uncheckedText: "This template runs Codex with no sandbox and no approvals: it runs anything, anywhere, without asking.",
    warning: (launch) => {
      if (launch.sandbox !== "danger-full-access") return "";
      return launch.approval === "never"
        ? "No sandbox and no approvals: Codex runs anything, anywhere, without asking."
        : "No sandbox: Codex commands can touch anything your user can.";
    },
    fanout: {
      models: ["gpt-6.3-astra", "gpt-6.2-sol", "gpt-6.1-terra", "gpt-6-luna"],
      candidates: [""],
      options: [
        {
          key: "approval",
          label: "Codex approval",
          choices: [["", "CLI default"], ["on-request", "on-request"], ["never", "never"]],
        },
        {
          key: "sandbox",
          label: "Codex sandbox",
          choices: [["", "CLI default"], ["workspace-write", "workspace-write"], ["read-only", "read-only"], ["danger-full-access", "danger-full-access"]],
        },
      ],
      warning: null,
    },
    replies: { bullet: /^• (?=\S)/, tool: null },
    rules: {
      field: "Command prefix",
      placeholder: "cargo test -p app",
      empty: "Write a command prefix.",
      confirmUser: false,
      files: [
        ["project", "project .codex/rules/default.rules"],
        ["user", "user ~/.codex/rules/default.rules"],
      ],
      text: (candidate) => candidate.pattern.join(" "),
      body: (rules) => ({ agent: "codex", patterns: rules.map((r) => r.split(/\s+/).filter(Boolean)) }),
    },
  };

  const list = [claude, codex];
  const byKind = new Map(list.map((agent) => [agent.kind, agent]));
  const of = (kind) => byKind.get(kind) || null;

  const products = list.map((agent) => agent.product);
  const joined = (names, word) => {
    const last = names[names.length - 1];
    if (names.length < 3) return names.join(` ${word} `);
    return `${names.slice(0, -1).join(", ")}, ${word} ${last}`;
  };

  return {
    list,
    of,
    is: (kind) => byKind.has(kind),
    fallback: claude,
    estimatesCost: (kind) => !!(of(kind) && of(kind).estimatesCost),
    noEndsTurn: (kind) => !!(of(kind) && of(kind).noEndsTurn),
    glyph: (kind) => (of(kind) ? of(kind).icon : "shell"),
    label: (kind) => (of(kind) ? of(kind).label : "Shell"),
    names: (key, word) => joined(list.map((agent) => agent[key]), word),
    either: joined(products, "or"),
    every: joined(products, "and"),
    orShell: joined(["", ...products], "or").slice(2),
  };
})();
