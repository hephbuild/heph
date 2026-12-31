// Command cla holds a pull request until everyone who wrote it has accepted
// CLA.md. It posts the verdict on the PR's head commit as the commit status
// "CLA", which the `master` ruleset requires.
//
// Who must accept: the PR's author, and the author of each of its commits.
// Accounts in CLA_EXEMPT need not: those are heph's maintainers. For a commit
// authored by a tool (a bot account, or one in CLA_TOOLS), the PR's author
// answers.
//
// How: the PR's author ticks the box of .github/pull_request_template.md, or
// comments `phrase` on the PR. Anyone else with a commit in it comments
// `phrase`: only the comment says who made it.
//
// A missing acceptance is a "failure" status and exit 0. Only an API error
// exits 1; no status is posted then, and a required status that is missing
// blocks the merge as a failed one does.
//
// Environment: GH_TOKEN, GH_REPO (owner/name), CLA_EXEMPT and CLA_TOOLS
// (space-separated logins), PR_NUMBER (empty: every open PR), and
// GITHUB_API_URL (Actions sets it; https://api.github.com otherwise).
// .github/workflows/cla.yml runs it.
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
	"regexp"
	"slices"
	"strings"
	"time"
)

const (
	// statusContext is the name the ruleset requires. tools/stack-status skips
	// it by this name.
	statusContext = "CLA"
	// phrase accepts the CLA when it is a line of its own in a PR comment.
	phrase = "I have read and accept the heph CLA " + version
	// version is CLA.md's. A new one asks everybody again, so an acceptance
	// always says which text it is of.
	version = "1.0"
	// maxCommits is where GitHub stops listing a PR's commits.
	maxCommits = 250
	perPage    = 100
)

func main() {
	env := func(k string) string {
		v := os.Getenv(k)
		if v == "" {
			fmt.Fprintf(os.Stderr, "cla: %s is not set\n", k)
			os.Exit(2)
		}
		return v
	}
	api := os.Getenv("GITHUB_API_URL")
	if api == "" {
		api = "https://api.github.com"
	}
	c := &checker{
		gh: &github{
			api:    strings.TrimSuffix(api, "/"),
			repo:   env("GH_REPO"),
			token:  env("GH_TOKEN"),
			client: &http.Client{Timeout: 30 * time.Second},
		},
		exempt: strings.Fields(os.Getenv("CLA_EXEMPT")),
		tools:  strings.Fields(os.Getenv("CLA_TOOLS")),
		out:    os.Stdout,
	}
	ctx, cancel := context.WithTimeout(context.Background(), 4*time.Minute)
	defer cancel()
	if err := c.run(ctx, os.Getenv("PR_NUMBER")); err != nil {
		fmt.Fprintf(os.Stderr, "cla: %v\n", err)
		os.Exit(1)
	}
}

type checker struct {
	gh            *github
	exempt, tools []string
	out           io.Writer
}

// run checks PR number, or every open PR when it is empty. One PR's error does
// not keep the others from being checked.
func (c *checker) run(ctx context.Context, number string) error {
	if number != "" {
		return c.check(ctx, number)
	}
	open, err := list[pull](ctx, c.gh, "pulls", url.Values{"state": {"open"}})
	if err != nil {
		return fmt.Errorf("listing the open PRs: %w", err)
	}
	var errs []error
	for _, pr := range open {
		errs = append(errs, c.check(ctx, fmt.Sprint(pr.Number)))
	}
	return errors.Join(errs...)
}

func (c *checker) check(ctx context.Context, number string) error {
	var pr pull
	if err := c.gh.get(ctx, "pulls/"+url.PathEscape(number), nil, &pr); err != nil {
		return fmt.Errorf("reading PR #%s: %w", number, err)
	}
	problem, err := c.problem(ctx, &pr)
	if err != nil {
		return err
	}
	state, description := "success", "Accepted by everyone who wrote this pull request."
	if problem != "" {
		state, description = "failure", problem
	}
	if err := c.gh.postStatus(ctx, pr.Head.SHA, state, description); err != nil {
		return err
	}
	fmt.Fprintf(c.out, "#%d (%s): %s: %s\n", pr.Number, pr.Head.SHA, state, description)
	return nil
}

// problem says what keeps pr from being covered by the CLA, or "".
func (c *checker) problem(ctx context.Context, pr *pull) (string, error) {
	if pr.Commits > maxCommits {
		return fmt.Sprintf("Over %d commits: GitHub doesn't list them all, so their authors can't be checked. Squash some.", maxCommits), nil
	}
	path := fmt.Sprintf("pulls/%d/commits", pr.Number)
	commits, err := list[commit](ctx, c.gh, path, nil)
	if err != nil {
		return "", fmt.Errorf("listing #%d's commits: %w", pr.Number, err)
	}
	// A push between the two reads: the commits are not the ones the status
	// would vouch for.
	if !slices.ContainsFunc(commits, func(k commit) bool { return k.SHA == pr.Head.SHA }) {
		return "", fmt.Errorf("#%d's commits don't include its head %s: it was pushed to during the check", pr.Number, pr.Head.SHA)
	}

	need := []string{pr.User.Login}
	for _, k := range commits {
		switch {
		case k.Author == nil || k.Author.Login == "":
			return fmt.Sprintf("Commit %.9s's email isn't linked to a GitHub account, so its author can't be checked.", k.SHA), nil
		case k.Author.Type == "Bot" || has(c.tools, k.Author.Login):
		case !has(need, k.Author.Login):
			need = append(need, k.Author.Login)
		}
	}
	need = slices.DeleteFunc(need, func(l string) bool { return has(c.exempt, l) })
	if len(need) == 0 {
		return "", nil
	}

	comments, err := list[comment](ctx, c.gh, fmt.Sprintf("issues/%d/comments", pr.Number), nil)
	if err != nil {
		return "", fmt.Errorf("listing #%d's comments: %w", pr.Number, err)
	}
	var missing []string
	for _, login := range need {
		ticked := strings.EqualFold(login, pr.User.Login) && ticksBox(pr.Body)
		commented := slices.ContainsFunc(comments, func(m comment) bool {
			return strings.EqualFold(m.User.Login, login) && saysPhrase(m.Body)
		})
		if !ticked && !commented {
			missing = append(missing, "@"+login)
		}
	}
	if len(missing) == 0 {
		return "", nil
	}
	// The instruction comes first: GitHub cuts a long description at the end.
	return fmt.Sprintf("Comment %q (or tick the PR's box). Missing: %s", phrase, strings.Join(missing, ", ")), nil
}

// has compares as GitHub does: logins are case-insensitive.
func has(logins []string, login string) bool {
	return slices.ContainsFunc(logins, func(l string) bool { return strings.EqualFold(l, login) })
}

var (
	// An unclosed comment hides everything after it, as it does on GitHub.
	htmlComment = regexp.MustCompile(`(?s)<!--.*?(?:-->|\z)`)
	// The template's line, ticked, at the start of a line: neither quoted nor
	// indented into a code block.
	tickedBox = regexp.MustCompile(`(?mi)^ {0,3}[-*+] \[x\] ` + regexp.QuoteMeta(
		"I have read and accept the [heph CLA "+version+"](https://github.com/hephbuild/heph/blob/master/CLA.md), for this contribution and my later ones",
	) + `\.?[ \t]*$`)
	said = regexp.MustCompile(`(?mi)^ {0,3}` + regexp.QuoteMeta(phrase) + `\.?[ \t]*$`)
)

func ticksBox(body string) bool   { return tickedBox.MatchString(visible(body)) }
func saysPhrase(body string) bool { return said.MatchString(visible(body)) }

// visible is a body without its HTML comments and fenced code blocks. GitHub
// stores what the web editor sends, with CRLF line ends.
func visible(body string) string {
	body = htmlComment.ReplaceAllString(strings.ReplaceAll(body, "\r\n", "\n"), "")
	var out strings.Builder
	fence := ""
	for line := range strings.Lines(body) {
		mark := strings.TrimSpace(line)
		switch {
		case fence != "":
			if strings.HasPrefix(mark, fence) {
				fence = ""
			}
		case strings.HasPrefix(mark, "```"), strings.HasPrefix(mark, "~~~"):
			fence = mark[:3]
		default:
			out.WriteString(line)
		}
	}
	return out.String()
}

// github is the part of the REST API that this program needs.
type github struct {
	api, repo, token string
	client           *http.Client
}

type user struct {
	Login string `json:"login"`
	Type  string `json:"type"`
}

type pull struct {
	Number  int    `json:"number"`
	Body    string `json:"body"`
	User    user   `json:"user"`
	Commits int    `json:"commits"`
	Head    struct {
		SHA string `json:"sha"`
	} `json:"head"`
}

type commit struct {
	SHA string `json:"sha"`
	// Author is the account the commit's email belongs to; null when none.
	Author *user `json:"author"`
}

type comment struct {
	Body string `json:"body"`
	User user   `json:"user"`
}

// list reads every page of a listing.
func list[T any](ctx context.Context, g *github, path string, q url.Values) ([]T, error) {
	var all []T
	for page := 1; ; page++ {
		pq := url.Values{"per_page": {fmt.Sprint(perPage)}, "page": {fmt.Sprint(page)}}
		for k, v := range q {
			pq[k] = v
		}
		var items []T
		if err := g.get(ctx, path, pq, &items); err != nil {
			return nil, err
		}
		all = append(all, items...)
		if len(items) < perPage {
			return all, nil
		}
	}
}

func (g *github) postStatus(ctx context.Context, sha, state, description string) error {
	// GitHub refuses a description over 140 characters.
	if r := []rune(description); len(r) > 140 {
		description = string(r[:139]) + "…"
	}
	body := map[string]string{
		"state":       state,
		"context":     statusContext,
		"target_url":  "https://github.com/" + g.repo + "/blob/master/CLA.md",
		"description": description,
	}
	if err := g.do(ctx, http.MethodPost, "statuses/"+url.PathEscape(sha), nil, body, nil); err != nil {
		return fmt.Errorf("posting %q on %s: %w", statusContext, sha, err)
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
