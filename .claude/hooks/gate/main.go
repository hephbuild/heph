// Command gate is the PreToolUse(Bash) hook that refuses the commands
// CLAUDE.md says an agent should not run by habit:
//
//   - tst, e2e: CI runs both on every push, and e2e is a full release build
//     each time. Without the gate, ten sessions ran them 30 and 132 times
//     locally. HEPH_FULL_SUITE=1 is the opt-in for the exceptions CLAUDE.md
//     allows ("Workflow", "e2e").
//   - sleep >= 30s in the foreground: in the same ten sessions, polling CI
//     took ~5h. gh run watch in the background wakes the session instead.
//   - git push / gh stack submit of a tree `lint` has not passed on: a red
//     Lint job costs a whole CI run to learn what `lint` says locally.
//     HEPH_PUSH_UNLINTED=1 is the opt-out. See lintstamp.go for how a
//     passing `lint` is recorded.
//   - sed -i, perl -i, a python read-replace-write: the written rule "use
//     Edit" is not enough, since one session broke it 390 times. Repeated
//     `sed -i` edits by line number also hit the wrong lines.
//     HEPH_SCRIPTED_EDIT=1 is the opt-in for the compiler-verified exception
//     (edits.go).
//
// It also tells the model how large its context is, once at 300k and once per
// 100k above that (context.go). This refuses nothing. The written rule in
// CLAUDE.md is not enough here either: with it, two sessions made 209 calls
// above 300k.
//
// The command is parsed with mvdan.cc/sh (shfmt's parser), so quoting,
// heredocs, command substitution and `bash -c` are read the way the shell
// reads them: `git commit -m "tst"` runs git, `echo $(tst)` runs tst.
//
// The decision goes out as PreToolUse JSON on stdout, never as an exit code.
// `go run` turns every non-zero exit into 1, which Claude Code treats as a
// non-blocking error. What the gate cannot read is allowed: bad JSON, or a
// command the parser rejects (zsh-only syntax) that does not mention a push. To
// refuse a legitimate command costs more than to let a suite run now and then.
//
// `gate lint <dir> [args...]` is the other mode: the wrapper a rewritten
// `lint` runs through (runLint).
package main

import (
	"encoding/json"
	"os"
)

type hookInput struct {
	Cwd            string         `json:"cwd"`
	SessionID      string         `json:"session_id"`
	TranscriptPath string         `json:"transcript_path"`
	AgentID        string         `json:"agent_id"`
	ToolInput      map[string]any `json:"tool_input"`
}

func main() {
	if len(os.Args) > 2 && os.Args[1] == "lint" {
		os.Exit(runLint(os.Args[2], os.Args[3:]))
	}

	var in hookInput
	if err := json.NewDecoder(os.Stdin).Decode(&in); err != nil {
		return
	}
	command, _ := in.ToolInput["command"].(string)
	background, _ := in.ToolInput["run_in_background"].(bool)

	if reason := check(command, gate{
		background: background,
		cwd:        in.Cwd,
		unlinted:   lintStamp,
	}); reason != "" {
		respond(map[string]any{
			"permissionDecision":       "deny",
			"permissionDecisionReason": reason,
		})
		return
	}

	// The output below sets no permissionDecision, so the command still goes
	// through the normal permission flow.
	out := map[string]any{}
	if notice := contextNotice(in.TranscriptPath, in.SessionID, in.AgentID, os.TempDir()); notice != "" {
		out["additionalContext"] = notice
	}
	// `go run -C` put this process in the gate's own directory.
	if gateDir, err := os.Getwd(); err == nil {
		if rewritten := stampLint(command, lintWrapper(gateDir)); rewritten != "" {
			in.ToolInput["command"] = rewritten
			out["updatedInput"] = in.ToolInput
		}
	}
	if len(out) > 0 {
		respond(out)
	}
}

func respond(out map[string]any) {
	out["hookEventName"] = "PreToolUse"
	_ = json.NewEncoder(os.Stdout).Encode(map[string]any{"hookSpecificOutput": out})
}
