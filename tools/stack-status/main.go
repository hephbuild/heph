// Command stack-status lets a stack merge on its top's run.
//
// `gh stack merge` holds every layer of a stack to the default branch's
// required status checks. The CI gate skips the middle layers, so they have
// none. A PR's checks are spread over one run of each workflow in WORKFLOWS.
// Given either of those runs on the top of a stack, this finds the latest run
// of each for the same commit, and posts each required check's result from
// them, as a commit status under the same name, on every middle layer whose
// head commit is in the tree they built.
//
// It vouches for nothing it cannot back with those runs. Nothing is posted:
//   - for a push, a fork's run, or a run of a commit the PR has since moved on
//     from;
//   - for a PR that targets the default branch, or for the bottom layer of a
//     stack: those always build and carry their own check runs;
//   - while one of the runs is still going: its completion starts a mirror too;
//   - when a required check is in none of the runs, as on a middle layer's own
//     (skipped) run, a build that stopped before its matrix expanded, or a
//     workflow whose run does not exist yet;
//   - on a layer whose head is not an ancestor of the commit the runs built.
//
// That is not a failure, and the program exits 0. Only an API error fails it.
//
// Several mirrors of one stack can be going at once, and the slowest may have
// read the oldest results. So after posting, each reads the runs again and
// starts over if they changed: whichever posts last has then posted the
// current results.
//
// Environment: GH_TOKEN, GH_REPO (owner/name), RUN_ID, DEFAULT_BRANCH,
// WORKFLOWS (workflow file names, space-separated), and GITHUB_API_URL (Actions
// sets it; https://api.github.com otherwise).
// .github/workflows/stack-status.yml runs it.
package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"slices"
	"strings"
	"time"
)

func main() {
	env := func(k string) string {
		v := os.Getenv(k)
		if v == "" {
			fmt.Fprintf(os.Stderr, "stack-status: %s is not set\n", k)
			os.Exit(2)
		}
		return v
	}
	api := os.Getenv("GITHUB_API_URL")
	if api == "" {
		api = "https://api.github.com"
	}
	gh := &github{
		api:    strings.TrimSuffix(api, "/"),
		repo:   env("GH_REPO"),
		token:  env("GH_TOKEN"),
		client: &http.Client{Timeout: 30 * time.Second},
	}
	ctx, cancel := context.WithTimeout(context.Background(), 4*time.Minute)
	defer cancel()
	m := &mirrorer{
		gh:            gh,
		workflows:     strings.Fields(env("WORKFLOWS")),
		defaultBranch: env("DEFAULT_BRANCH"),
		out:           os.Stdout,
	}
	if err := m.mirror(ctx, env("RUN_ID")); err != nil {
		fmt.Fprintf(os.Stderr, "stack-status: %v\n", err)
		os.Exit(1)
	}
}

// maxDepth bounds the walk down a stack, so a cycle of bases cannot spin.
const maxDepth = 64

// claContext is the one required check that is not a job of the runs:
// tools/cla posts it on every PR, middle layers included, about that PR's own
// authors. The top's says nothing about a layer's.
const claContext = "CLA"

// errNothing ends a mirror that has nothing to vouch with or for.
type errNothing string

func (e errNothing) Error() string { return string(e) }

// status is one required check's result in the top's runs.
type status struct {
	context, state, conclusion, url string
}

// mirrorer posts the results of a stack's top onto the layers under it, and
// reports what it did on out as Actions workflow commands.
type mirrorer struct {
	gh *github
	// workflows are the files under .github/workflows whose runs hold a PR's
	// checks.
	workflows     []string
	defaultBranch string
	out           io.Writer
	// posted is the runs whose results it last mirrored, nil before it has.
	posted []attempt
}

// mirror posts the required check results of the PR that run runID is of onto
// the middle layers of the stack that PR is the top of.
func (m *mirrorer) mirror(ctx context.Context, runID string) error {
	err := m.doMirror(ctx, runID)
	if nothing, ok := errors.AsType[errNothing](err); ok {
		what := "Nothing to mirror"
		if m.posted != nil {
			what = "Mirrored results that have changed since, and stopped"
		}
		fmt.Fprintf(m.out, "%s: %s\n", what, nothing)
		fmt.Fprintf(m.out, "::notice title=Stack status::%s: %s\n", what, nothing)
		return nil
	}
	return err
}

func (m *mirrorer) doMirror(ctx context.Context, runID string) error {
	given, err := m.gh.run(ctx, runID)
	if err != nil {
		return err
	}
	if given.Event != "pull_request" {
		return errNothing(fmt.Sprintf("run %s is a %q run, not a pull request's.", runID, given.Event))
	}
	if given.HeadRepository.FullName != m.gh.repo {
		return errNothing(fmt.Sprintf("run %s is from a fork (%s): no layer of a stack in %s can be under it.", runID, given.HeadRepository.FullName, m.gh.repo))
	}

	// The ruleset is the list: nothing here goes stale when it changes.
	contexts, err := m.gh.requiredChecks(ctx, m.defaultBranch)
	if err != nil {
		return err
	}
	if len(contexts) == 0 {
		return errNothing(fmt.Sprintf("%q requires no status checks.", m.defaultBranch))
	}

	// Until what was posted is what the runs say. Every round reads all of it
	// again, the top's head included: a push while this posts has runs of its
	// own, whose mirror this one could overwrite. ctx bounds the rounds.
	for {
		top, err := m.top(ctx, given.HeadBranch)
		if err != nil {
			return err
		}
		if m.posted == nil && top.Head.SHA != given.HeadSHA {
			return errNothing(fmt.Sprintf("#%d has moved on to %s since run %s built %s.", top.Number, top.Head.SHA, runID, given.HeadSHA))
		}
		runs, err := m.finishedRuns(ctx, top, given.HeadBranch)
		if err != nil {
			return err
		}
		if m.posted != nil && slices.Equal(runs, m.posted) {
			return nil
		}
		statuses, err := m.results(ctx, top, runs, contexts)
		if err != nil {
			return err
		}
		if err := m.post(ctx, top, statuses); err != nil {
			return err
		}
		m.posted = runs
	}
}

// top is the open PR of branch, if there can be layers under it.
func (m *mirrorer) top(ctx context.Context, branch string) (*pull, error) {
	top, err := m.gh.prOf(ctx, branch)
	if err != nil {
		return nil, err
	}
	if top == nil {
		return nil, errNothing(fmt.Sprintf("no single open PR has %q as its head.", branch))
	}
	if top.Base.Ref == m.defaultBranch {
		return nil, errNothing(fmt.Sprintf("#%d targets %q, so it carries its own checks and has no layer under it.", top.Number, m.defaultBranch))
	}
	return top, nil
}

// attempt is one attempt of a run: a re-run keeps the id.
type attempt struct{ id, number int64 }

// finishedRuns is the latest run of each workflow for top's head commit. A
// workflow without one is left out: the checks it would hold are then missing
// from the results, unless another run has them.
func (m *mirrorer) finishedRuns(ctx context.Context, top *pull, branch string) ([]attempt, error) {
	var runs []attempt
	for _, wf := range m.workflows {
		id, err := m.gh.latestRun(ctx, wf, branch, top.Head.SHA)
		if err != nil {
			return nil, err
		}
		if id == 0 {
			fmt.Fprintf(m.out, "%s has no run for %s.\n", wf, top.Head.SHA)
			continue
		}
		// Read on its own: the list can lag behind the run.
		r, err := m.gh.run(ctx, fmt.Sprint(id))
		if err != nil {
			return nil, err
		}
		if r.Status != "completed" {
			return nil, errNothing(fmt.Sprintf("#%d's %s run %d is %s. Its completion starts another mirror.", top.Number, wf, id, r.Status))
		}
		runs = append(runs, attempt{id: id, number: r.RunAttempt})
	}
	if len(runs) == 0 {
		return nil, errNothing(fmt.Sprintf("no run of %s for %s.", strings.Join(m.workflows, " or "), top.Head.SHA))
	}
	return runs, nil
}

// results is each required check's result in runs.
func (m *mirrorer) results(ctx context.Context, top *pull, runs []attempt, contexts []string) ([]status, error) {
	jobs := map[string]job{}
	for _, r := range runs {
		if err := m.gh.jobs(ctx, r.id, jobs); err != nil {
			return nil, err
		}
	}
	statuses := make([]status, 0, len(contexts))
	for _, c := range contexts {
		if c == claContext {
			continue
		}
		j, ok := jobs[c]
		if !ok {
			return nil, errNothing(fmt.Sprintf("the runs of #%d have no %q job: it did not build, so they vouch for nothing.", top.Number, c))
		}
		if j.Conclusion == nil {
			return nil, errNothing(fmt.Sprintf("%q of #%d is running again. Its completion starts another mirror.", c, top.Number))
		}
		statuses = append(statuses, status{context: c, state: stateOf(*j.Conclusion), conclusion: *j.Conclusion, url: j.HTMLURL})
	}
	return statuses, nil
}

// post goes down the stack from top, base by base, to the layer that targets
// the default branch. That one (the bottom) has its own runs and is left alone.
func (m *mirrorer) post(ctx context.Context, top *pull, statuses []status) error {
	base := top.Base.Ref
	for range maxDepth {
		if base == m.defaultBranch {
			return nil
		}
		layer, err := m.gh.prOf(ctx, base)
		if err != nil {
			return err
		}
		if layer == nil {
			fmt.Fprintf(m.out, "::warning title=Stack status::no single open PR has %q as its head; the layers under it get nothing.\n", base)
			return nil
		}
		if layer.Base.Ref == m.defaultBranch {
			fmt.Fprintf(m.out, "#%d is the bottom of the stack: it builds on its own.\n", layer.Number)
			return nil
		}
		in, rel, err := m.gh.contains(ctx, top.Head.SHA, layer.Head.SHA)
		if err != nil {
			return err
		}
		if !in {
			fmt.Fprintf(m.out, "::warning title=Stack status::#%d's head %s is not in the tree #%d's runs built (%s): it gets nothing until a run covers it.\n", layer.Number, layer.Head.SHA, top.Number, rel)
		} else {
			for _, s := range statuses {
				if err := m.gh.postStatus(ctx, layer.Head.SHA, s, fmt.Sprintf("#%d's run: %s", top.Number, s.conclusion)); err != nil {
					return err
				}
			}
			fmt.Fprintf(m.out, "#%d (%s): %d checks from #%d's runs of %s.\n", layer.Number, layer.Head.SHA, len(statuses), top.Number, top.Head.SHA)
		}
		base = layer.Base.Ref
	}
	fmt.Fprintf(m.out, "::warning title=Stack status::stopped after %d layers below #%d.\n", maxDepth, top.Number)
	return nil
}

// stateOf maps a job's conclusion to a commit status state. Anything but
// success is a failure: a red check stays red on the layers, so their PR pages
// say which run to read.
func stateOf(conclusion string) string {
	if conclusion == "success" {
		return "success"
	}
	return "failure"
}

// github is the slice of the REST API this needs.
type github struct {
	api, repo, token string
	client           *http.Client
}

type workflowRun struct {
	ID             int64  `json:"id"`
	RunAttempt     int64  `json:"run_attempt"`
	Status         string `json:"status"`
	Event          string `json:"event"`
	HeadSHA        string `json:"head_sha"`
	HeadBranch     string `json:"head_branch"`
	HeadRepository struct {
		FullName string `json:"full_name"`
	} `json:"head_repository"`
}

type pull struct {
	Number int `json:"number"`
	Base   struct {
		Ref string `json:"ref"`
	} `json:"base"`
	Head struct {
		SHA string `json:"sha"`
	} `json:"head"`
}

type job struct {
	Name       string  `json:"name"`
	Conclusion *string `json:"conclusion"`
	HTMLURL    string  `json:"html_url"`
}

func (g *github) run(ctx context.Context, id string) (*workflowRun, error) {
	var r workflowRun
	if err := g.get(ctx, "actions/runs/"+url.PathEscape(id), nil, &r); err != nil {
		return nil, fmt.Errorf("reading run %s: %w", id, err)
	}
	return &r, nil
}

// latestRun is the id of the newest pull_request run of a workflow file for
// commit sha of branch, or 0 if there is none.
func (g *github) latestRun(ctx context.Context, workflow, branch, sha string) (int64, error) {
	var resp struct {
		WorkflowRuns []workflowRun `json:"workflow_runs"`
	}
	q := url.Values{"event": {"pull_request"}, "branch": {branch}, "head_sha": {sha}, "per_page": {"100"}}
	if err := g.get(ctx, "actions/workflows/"+url.PathEscape(workflow)+"/runs", q, &resp); err != nil {
		return 0, fmt.Errorf("listing the runs of %s for %s: %w", workflow, sha, err)
	}
	var latest int64
	for _, r := range resp.WorkflowRuns {
		// A fork can have a branch of the same name at the same commit.
		if r.HeadRepository.FullName == g.repo {
			latest = max(latest, r.ID)
		}
	}
	return latest, nil
}

// prOf is the open PR whose head is branch, or nil unless there is exactly one.
func (g *github) prOf(ctx context.Context, branch string) (*pull, error) {
	owner, _, _ := strings.Cut(g.repo, "/")
	var prs []pull
	q := url.Values{"state": {"open"}, "head": {owner + ":" + branch}}
	if err := g.get(ctx, "pulls", q, &prs); err != nil {
		return nil, fmt.Errorf("listing the open PRs with head %q: %w", branch, err)
	}
	if len(prs) != 1 {
		return nil, nil
	}
	return &prs[0], nil
}

func (g *github) requiredChecks(ctx context.Context, branch string) ([]string, error) {
	var rules []struct {
		Type       string `json:"type"`
		Parameters struct {
			RequiredStatusChecks []struct {
				Context string `json:"context"`
			} `json:"required_status_checks"`
		} `json:"parameters"`
	}
	if err := g.get(ctx, "rules/branches/"+url.PathEscape(branch), nil, &rules); err != nil {
		return nil, fmt.Errorf("reading the rules for %q: %w", branch, err)
	}
	var contexts []string
	for _, r := range rules {
		if r.Type != "required_status_checks" {
			continue
		}
		for _, c := range r.Parameters.RequiredStatusChecks {
			contexts = append(contexts, c.Context)
		}
	}
	return contexts, nil
}

// jobs adds the latest attempt of each of the run's jobs to byName. Of two
// jobs with one name, a success never hides the other.
func (g *github) jobs(ctx context.Context, runID int64, byName map[string]job) error {
	const perPage = 100
	for page := 1; ; page++ {
		var resp struct {
			Jobs []job `json:"jobs"`
		}
		q := url.Values{"filter": {"latest"}, "per_page": {fmt.Sprint(perPage)}, "page": {fmt.Sprint(page)}}
		if err := g.get(ctx, fmt.Sprintf("actions/runs/%d/jobs", runID), q, &resp); err != nil {
			return fmt.Errorf("listing run %d's jobs: %w", runID, err)
		}
		for _, j := range resp.Jobs {
			if _, seen := byName[j.Name]; seen && j.Conclusion != nil && *j.Conclusion == "success" {
				continue
			}
			byName[j.Name] = j
		}
		if len(resp.Jobs) < perPage {
			return nil
		}
	}
}

// contains reports whether commit is an ancestor of (or is) head, with the
// compare API's word for how they relate.
func (g *github) contains(ctx context.Context, head, commit string) (bool, string, error) {
	var c struct {
		Status string `json:"status"`
	}
	if err := g.get(ctx, "compare/"+url.PathEscape(commit)+"..."+url.PathEscape(head), nil, &c); err != nil {
		return false, "", fmt.Errorf("comparing %s with %s: %w", commit, head, err)
	}
	// `ahead`: head is ahead of commit and not behind it.
	return c.Status == "ahead" || c.Status == "identical", c.Status, nil
}

func (g *github) postStatus(ctx context.Context, sha string, s status, description string) error {
	body := map[string]string{
		"state":       s.state,
		"context":     s.context,
		"target_url":  s.url,
		"description": description,
	}
	if err := g.do(ctx, http.MethodPost, "statuses/"+url.PathEscape(sha), nil, body, nil); err != nil {
		return fmt.Errorf("posting %q on %s: %w", s.context, sha, err)
	}
	return nil
}

func (g *github) get(ctx context.Context, path string, q url.Values, out any) error {
	return g.do(ctx, http.MethodGet, path, q, nil, out)
}

// do calls repos/<repo>/<path>. A non-2xx answer is an error carrying the
// start of its body.
func (g *github) do(ctx context.Context, method, path string, q url.Values, body, out any) error {
	u := g.api + "/repos/" + g.repo + "/" + path
	if len(q) > 0 {
		u += "?" + q.Encode()
	}
	var reqBody io.Reader
	if body != nil {
		b, err := json.Marshal(body)
		if err != nil {
			return fmt.Errorf("encoding the request: %w", err)
		}
		reqBody = bytes.NewReader(b)
	}
	req, err := http.NewRequestWithContext(ctx, method, u, reqBody)
	if err != nil {
		return fmt.Errorf("building %s %s: %w", method, u, err)
	}
	req.Header.Set("Accept", "application/vnd.github+json")
	req.Header.Set("Authorization", "Bearer "+g.token)
	req.Header.Set("X-GitHub-Api-Version", "2022-11-28")
	if body != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	resp, err := g.client.Do(req)
	if err != nil {
		return fmt.Errorf("%s %s: %w", method, u, err)
	}
	defer resp.Body.Close()
	if resp.StatusCode/100 != 2 {
		msg, _ := io.ReadAll(io.LimitReader(resp.Body, 512))
		return fmt.Errorf("%s %s: %s: %s", method, u, resp.Status, bytes.TrimSpace(msg))
	}
	if out == nil {
		return nil
	}
	if err := json.NewDecoder(resp.Body).Decode(out); err != nil {
		return fmt.Errorf("decoding %s %s: %w", method, u, err)
	}
	return nil
}
