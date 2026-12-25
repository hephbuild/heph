package main

import (
	"encoding/json"
	"fmt"
	"maps"
	"net/http"
	"net/http/httptest"
	"slices"
	"strings"
	"sync"
	"testing"
)

// fakeGitHub serves GETs from fixtures keyed by path (plus `head` for the PR
// list), records each status posted, and answers 404 to anything else — so a
// case also proves what the mirror does *not* ask.
type fakeGitHub struct {
	t        *testing.T
	mu       sync.Mutex
	fixtures map[string]any
	posts    []post
	// onFirstPost changes the fixtures while a mirror is posting.
	onFirstPost func()
}

type post struct{ sha, context, state, description, url string }

const (
	repo   = "o/r"
	ci     = "heph.yml"
	darwin = "test-darwin.yml"
)

// stack is a fake GitHub holding one stack: b1 (bottom, targets master) ←
// b2 ← b3 ← b4 (top), whose heads are s1…s4, and two finished runs that built
// s4 for b4: 7 of heph.yml and 8 of test-darwin.yml, each with one of the two
// required checks, green.
func stack(t *testing.T) *fakeGitHub {
	f := &fakeGitHub{t: t, fixtures: map[string]any{}}
	f.list(ci, "s4", prRun(7, "s4"))
	f.list(darwin, "s4", prRun(8, "s4"))
	for n, base := range []string{"master", "b1", "b2", "b3"} {
		f.pr(n+1, base, fmt.Sprintf("s%d", n+1))
	}
	f.fixtures["rules/branches/master"] = []any{
		map[string]any{"type": "deletion"},
		map[string]any{"type": "required_status_checks", "parameters": map[string]any{
			"required_status_checks": []any{
				map[string]any{"context": "Test linux/amd64", "integration_id": 15368},
				map[string]any{"context": "Test darwin/arm64", "integration_id": 15368},
				// Not a job of either run: tools/cla posts it on each layer itself,
				// so it is neither mirrored nor a reason to mirror nothing.
				map[string]any{"context": "CLA", "integration_id": 15368},
			},
		}},
	}
	f.jobs(7, map[string]any{"Gate": "success", "Test linux/amd64": "success"})
	f.jobs(8, map[string]any{"Gate": "success", "Test darwin/arm64": "success"})
	f.compare("s2", "ahead")
	f.compare("s3", "ahead")
	return f
}

// prRun is a finished first attempt of a run on b4, with changes applied.
func prRun(id int, sha string, changes ...func(map[string]any)) map[string]any {
	r := map[string]any{
		"id": id, "run_attempt": 1, "status": "completed",
		"event": "pull_request", "head_sha": sha, "head_branch": "b4",
		"head_repository": map[string]any{"full_name": repo},
	}
	for _, c := range changes {
		c(r)
	}
	return r
}

func with(key string, value any) func(map[string]any) {
	return func(r map[string]any) { r[key] = value }
}

// run sets what a run answers when read by id.
func (f *fakeGitHub) run(r map[string]any) {
	f.fixtures[fmt.Sprintf("actions/runs/%d", r["id"])] = r
}

// list sets a workflow's runs for b4 at sha, and each run itself.
func (f *fakeGitHub) list(workflow, sha string, runs ...map[string]any) {
	for _, r := range runs {
		f.run(r)
	}
	f.fixtures["actions/workflows/"+workflow+"/runs?"+sha] = map[string]any{"workflow_runs": runs}
}

func (f *fakeGitHub) pr(n int, base, sha string) {
	f.fixtures[fmt.Sprintf("pulls?head=o:b%d", n)] = []any{map[string]any{
		"number": n, "base": map[string]any{"ref": base}, "head": map[string]any{"sha": sha},
	}}
}

// jobs sets a run's jobs; a nil conclusion is a job still running.
func (f *fakeGitHub) jobs(run int, conclusions map[string]any) {
	var jobs []any
	for name, c := range conclusions {
		jobs = append(jobs, map[string]any{"name": name, "conclusion": c, "html_url": "https://ci/" + name})
	}
	f.fixtures[fmt.Sprintf("actions/runs/%d/jobs?page=1", run)] = map[string]any{"jobs": jobs}
}

func (f *fakeGitHub) compare(layer, status string) {
	f.fixtures["compare/"+layer+"...s4"] = map[string]any{"status": status}
}

func (f *fakeGitHub) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	f.mu.Lock()
	defer f.mu.Unlock()
	path, ok := strings.CutPrefix(r.URL.Path, "/repos/"+repo+"/")
	if !ok {
		http.NotFound(w, r)
		return
	}
	if r.Header.Get("Authorization") != "Bearer tok" {
		http.Error(w, "no token", http.StatusUnauthorized)
		return
	}
	if r.Method == http.MethodPost {
		sha, ok := strings.CutPrefix(path, "statuses/")
		if !ok {
			http.NotFound(w, r)
			return
		}
		var b map[string]string
		if err := json.NewDecoder(r.Body).Decode(&b); err != nil {
			http.Error(w, err.Error(), http.StatusBadRequest)
			return
		}
		f.posts = append(f.posts, post{sha, b["context"], b["state"], b["description"], b["target_url"]})
		if hook := f.onFirstPost; hook != nil {
			f.onFirstPost = nil
			hook()
		}
		w.WriteHeader(http.StatusCreated)
		return
	}
	key := path
	switch {
	case strings.HasPrefix(path, "actions/workflows/"):
		q := r.URL.Query()
		if q.Get("event") != "pull_request" || q.Get("branch") != "b4" {
			http.Error(w, "the mirror only reads the top's own pull_request runs", http.StatusBadRequest)
			return
		}
		key += "?" + q.Get("head_sha")
	case path == "pulls":
		if r.URL.Query().Get("state") != "open" {
			http.Error(w, "the mirror only reads open PRs", http.StatusBadRequest)
			return
		}
		key += "?head=" + r.URL.Query().Get("head")
	case strings.HasSuffix(path, "/jobs"):
		if r.URL.Query().Get("filter") != "latest" {
			http.Error(w, "the mirror reads each job's latest attempt", http.StatusBadRequest)
			return
		}
		key += "?page=" + r.URL.Query().Get("page")
	}
	body, ok := f.fixtures[key]
	if !ok {
		f.t.Errorf("unexpected GET %s", key)
		http.NotFound(w, r)
		return
	}
	_ = json.NewEncoder(w).Encode(body)
}

func mirrorOf(srv *httptest.Server, out *strings.Builder) *mirrorer {
	return &mirrorer{
		gh:            &github{api: srv.URL, repo: repo, token: "tok", client: srv.Client()},
		workflows:     []string{ci, darwin},
		defaultBranch: "master",
		out:           out,
	}
}

// mirror runs the mirror for run 7 against f and returns the statuses that
// stand after it (sorted) and what it printed.
func (f *fakeGitHub) mirror(t *testing.T) ([]post, string) {
	t.Helper()
	return f.mirrorRun(t, "7")
}

func (f *fakeGitHub) mirrorRun(t *testing.T, id string) ([]post, string) {
	t.Helper()
	srv := httptest.NewServer(f)
	defer srv.Close()
	var out strings.Builder
	if err := mirrorOf(srv, &out).mirror(t.Context(), id); err != nil {
		t.Fatalf("mirror: %v\n%s", err, out.String())
	}
	return f.standing(), out.String()
}

// standing is what GitHub shows: the last status posted per commit and context.
func (f *fakeGitHub) standing() []post {
	last := map[string]post{}
	for _, p := range f.posts {
		last[p.sha+"\x00"+p.context] = p
	}
	var posts []post
	for _, k := range slices.Sorted(maps.Keys(last)) {
		posts = append(posts, last[k])
	}
	return posts
}

func both(sha, linux, mac string) []post {
	return []post{
		{sha, "Test darwin/arm64", mac, "#4's run: " + mac, "https://ci/Test darwin/arm64"},
		{sha, "Test linux/amd64", linux, "#4's run: " + linux, "https://ci/Test linux/amd64"},
	}
}

func onBothLayers(linux, mac string) []post {
	return slices.Concat(both("s2", linux, mac), both("s3", linux, mac))
}

// The top's two green runs make every middle layer carry each required check,
// green, and leave the bottom (its own runs) and the top (its own checks)
// alone. Either run's id gets there.
func TestTheTopsRunsReachEveryMiddleLayer(t *testing.T) {
	for _, id := range []string{"7", "8"} {
		t.Run("run "+id, func(t *testing.T) {
			f := stack(t)
			posts, _ := f.mirrorRun(t, id)
			if want := onBothLayers("success", "success"); !slices.Equal(posts, want) {
				t.Fatalf("posted\n%v\nwant\n%v", posts, want)
			}
			if len(f.posts) != 4 {
				t.Fatalf("posted more than once each: %v", f.posts)
			}
		})
	}
}

// With one run finished and the other still going, nothing is posted, whichever
// one it is. The mirror the other's completion starts posts both.
func TestTheLastRunToFinishPosts(t *testing.T) {
	workflows := map[int]string{7: ci, 8: darwin}
	for going, workflow := range workflows {
		t.Run(workflow+" is last", func(t *testing.T) {
			f := stack(t)
			f.run(prRun(going, "s4", with("status", "in_progress")))
			finished := fmt.Sprint(15 - going)
			posts, out := f.mirrorRun(t, finished)
			if len(posts) != 0 || !strings.Contains(out, "Nothing to mirror") {
				t.Fatalf("posted %v\n%s", posts, out)
			}
			f.run(prRun(going, "s4"))
			posts, _ = f.mirrorRun(t, fmt.Sprint(going))
			if want := onBothLayers("success", "success"); !slices.Equal(posts, want) {
				t.Fatalf("posted\n%v\nwant\n%v", posts, want)
			}
		})
	}
}

// A PR from before test-darwin.yml has every check in its one run.
func TestAWorkflowWithoutARunIsDoneWithout(t *testing.T) {
	f := stack(t)
	f.list(darwin, "s4")
	f.jobs(7, map[string]any{"Test linux/amd64": "success", "Test darwin/arm64": "success"})
	posts, _ := f.mirror(t)
	if want := onBothLayers("success", "success"); !slices.Equal(posts, want) {
		t.Fatalf("posted\n%v\nwant\n%v", posts, want)
	}
}

// Of several runs of a workflow for one commit (an `edited` event starts
// another), the newest counts, and a fork's never does.
func TestTheNewestRunOfAWorkflowCounts(t *testing.T) {
	runs := []map[string]any{
		prRun(20, "s4", with("head_repository", map[string]any{"full_name": "fork/r"})),
		prRun(8, "s4"),
		prRun(6, "s4"),
	}
	for _, order := range []string{"newest first", "oldest first"} {
		t.Run(order, func(t *testing.T) {
			f := stack(t)
			f.list(darwin, "s4", runs...)
			f.jobs(6, map[string]any{"Test darwin/arm64": "cancelled"})
			f.jobs(20, map[string]any{"Test darwin/arm64": "failure"})
			posts, _ := f.mirror(t)
			if want := onBothLayers("success", "success"); !slices.Equal(posts, want) {
				t.Fatalf("posted\n%v\nwant\n%v", posts, want)
			}
		})
		slices.Reverse(runs)
	}
}

// The label can re-run the darwin test while this posts the cancelled one. The
// re-run's end starts another mirror, and this one does not claim it did
// nothing.
func TestAMirrorThatPostedDoesNotSayNothing(t *testing.T) {
	f := stack(t)
	f.onFirstPost = func() {
		f.run(prRun(8, "s4", with("run_attempt", 2), with("status", "queued")))
	}
	posts, out := f.mirror(t)
	if len(posts) != 4 {
		t.Fatalf("posted %v", posts)
	}
	if strings.Contains(out, "Nothing to mirror") || !strings.Contains(out, "::notice title=Stack status::Mirrored") {
		t.Fatalf("the output denies the posts:\n%s", out)
	}
}

// GitHub lets a skipped or neutral required check through. On a layer that
// would be a pass nothing ran for.
func TestAnythingButSuccessIsAFailure(t *testing.T) {
	for conclusion, want := range map[string]string{
		"success":   "success",
		"failure":   "failure",
		"cancelled": "failure",
		"skipped":   "failure",
		"neutral":   "failure",
		"timed_out": "failure",
	} {
		if got := stateOf(conclusion); got != want {
			t.Errorf("stateOf(%q) = %q, want %q", conclusion, got, want)
		}
	}
}

// A check name in both runs is green only if it is green in both, in either
// order.
func TestASuccessDoesNotHideAFailureOfTheSameName(t *testing.T) {
	for _, red := range []int{7, 8} {
		f := stack(t)
		f.jobs(7, map[string]any{"Test linux/amd64": "success", "Test darwin/arm64": "success"})
		f.jobs(8, map[string]any{"Test darwin/arm64": "success"})
		f.jobs(red, map[string]any{"Test linux/amd64": "success", "Test darwin/arm64": "failure"})
		posts, _ := f.mirror(t)
		if want := onBothLayers("success", "failure"); !slices.Equal(posts, want) {
			t.Fatalf("red in run %d: posted\n%v\nwant\n%v", red, posts, want)
		}
	}
}

// `ci/premium-mac-runner-test` cancels the darwin run and re-runs it under the
// same id. The new attempt's result is what stands, whatever the cancelled one
// left behind.
func TestACancelledRunThatIsRerunEndsWithItsNewResult(t *testing.T) {
	f := stack(t)
	f.jobs(8, map[string]any{"Test darwin/arm64": "cancelled"})
	if posts, _ := f.mirrorRun(t, "8"); posts[0].state != "failure" {
		t.Fatalf("a cancelled test is not a pass: %v", posts)
	}

	f.run(prRun(8, "s4", with("run_attempt", 2), with("status", "queued")))
	f.jobs(8, map[string]any{"Test darwin/arm64": nil})
	before := len(f.posts)
	if f.mirrorRun(t, "7"); len(f.posts) != before {
		t.Fatalf("posted while the re-run was going: %v", f.posts[before:])
	}

	f.run(prRun(8, "s4", with("run_attempt", 2)))
	f.jobs(8, map[string]any{"Test darwin/arm64": "success"})
	posts, _ := f.mirrorRun(t, "8")
	if want := onBothLayers("success", "success"); !slices.Equal(posts, want) {
		t.Fatalf("stands\n%v\nwant\n%v", posts, want)
	}
}

// The runs changed while this mirror was posting, and the mirror of the change
// may already be done. This one's stale posts must not stand.
func TestAMirrorOvertakenByNewResultsPostsThose(t *testing.T) {
	cases := []struct {
		what   string
		change func(*fakeGitHub)
	}{
		{"the cancelled run was re-run", func(f *fakeGitHub) {
			f.run(prRun(8, "s4", with("run_attempt", 2)))
			f.jobs(8, map[string]any{"Test darwin/arm64": "success"})
		}},
		{"a newer run of the same commit", func(f *fakeGitHub) {
			f.list(darwin, "s4", prRun(9, "s4"), prRun(8, "s4"))
			f.jobs(9, map[string]any{"Test darwin/arm64": "success"})
		}},
		{"the top was pushed to", func(f *fakeGitHub) {
			f.pr(4, "b3", "s4-new")
			f.list(ci, "s4-new", prRun(10, "s4-new"))
			f.list(darwin, "s4-new", prRun(11, "s4-new"))
			f.jobs(10, map[string]any{"Test linux/amd64": "success"})
			f.jobs(11, map[string]any{"Test darwin/arm64": "success"})
			f.fixtures["compare/s2...s4-new"] = map[string]any{"status": "ahead"}
			f.fixtures["compare/s3...s4-new"] = map[string]any{"status": "ahead"}
		}},
	}
	for _, c := range cases {
		t.Run(c.what, func(t *testing.T) {
			f := stack(t)
			f.jobs(8, map[string]any{"Test darwin/arm64": "cancelled"})
			f.onFirstPost = func() { c.change(f) }
			posts, _ := f.mirrorRun(t, "8")
			if want := onBothLayers("success", "success"); !slices.Equal(posts, want) {
				t.Fatalf("stands\n%v\nwant\n%v", posts, want)
			}
		})
	}
}

// A red check in the top's run is red on the layers too, not left pending:
// the PR page then says which run to read.
func TestAFailedCheckIsMirroredAsAFailure(t *testing.T) {
	f := stack(t)
	f.jobs(7, map[string]any{"Test linux/amd64": "failure"})
	posts, _ := f.mirror(t)
	if want := onBothLayers("failure", "success"); !slices.Equal(posts, want) {
		t.Fatalf("posted\n%v\nwant\n%v", posts, want)
	}
}

// A layer pushed without the top rebased onto it is not in the tree that ran:
// it gets nothing, and the layer under it, which is, still does.
func TestALayerOutsideTheTopsTreeGetsNothing(t *testing.T) {
	f := stack(t)
	f.compare("s3", "diverged")
	posts, out := f.mirror(t)
	if want := both("s2", "success", "success"); !slices.Equal(posts, want) {
		t.Fatalf("posted\n%v\nwant\n%v", posts, want)
	}
	if !strings.Contains(out, "#3's head s3 is not in the tree") {
		t.Fatalf("no warning for the diverged layer:\n%s", out)
	}
}

// More than one page of jobs: a required check on the second page is found.
func TestJobsArePaged(t *testing.T) {
	f := stack(t)
	var page1 []any
	for i := range 100 {
		page1 = append(page1, map[string]any{"name": fmt.Sprintf("filler %d", i), "conclusion": "success"})
	}
	f.fixtures["actions/runs/7/jobs?page=1"] = map[string]any{"jobs": page1}
	f.fixtures["actions/runs/7/jobs?page=2"] = map[string]any{"jobs": []any{
		map[string]any{"name": "Test linux/amd64", "conclusion": "success", "html_url": "https://ci/Test linux/amd64"},
	}}
	posts, _ := f.mirror(t)
	if len(posts) != 4 {
		t.Fatalf("posted %v", posts)
	}
}

// Each case where the run vouches for nothing posts nothing and succeeds: a
// red mirror job on every PR run would bury the real ones.
func TestARunThatVouchesForNothingPostsNothing(t *testing.T) {
	cases := []struct {
		what  string
		setup func(*fakeGitHub)
	}{
		{"a middle layer's own run, whose matrix jobs never expanded", func(f *fakeGitHub) {
			for _, run := range []int{7, 8} {
				f.jobs(run, map[string]any{
					"Gate": "success",
					"Test ${{ matrix.os }}/${{ matrix.arch }}": "skipped",
				})
			}
		}},
		{"a required check whose workflow has no run", func(f *fakeGitHub) { f.list(darwin, "s4") }},
		{"a job already running again in a run read as finished", func(f *fakeGitHub) {
			f.jobs(7, map[string]any{"Test linux/amd64": nil})
		}},
		{"no run of either workflow", func(f *fakeGitHub) {
			f.list(ci, "s4")
			f.list(darwin, "s4")
		}},
		{"a run of a commit the top has since moved on from", func(f *fakeGitHub) { f.pr(4, "b3", "s4-new") }},
		{"a PR that targets the default branch", func(f *fakeGitHub) { f.pr(4, "master", "s4") }},
		{"a push to master", func(f *fakeGitHub) {
			f.run(prRun(7, "s4", with("event", "push"), with("head_branch", "master")))
		}},
		{"a fork's run", func(f *fakeGitHub) {
			f.run(prRun(7, "s4", with("head_repository", map[string]any{"full_name": "fork/r"})))
		}},
		{"a default branch with no required checks", func(f *fakeGitHub) {
			f.fixtures["rules/branches/master"] = []any{map[string]any{"type": "deletion"}}
		}},
		{"a head branch with two open PRs", func(f *fakeGitHub) {
			f.fixtures["pulls?head=o:b4"] = []any{
				map[string]any{"number": 4, "base": map[string]any{"ref": "b3"}, "head": map[string]any{"sha": "s4"}},
				map[string]any{"number": 9, "base": map[string]any{"ref": "b2"}, "head": map[string]any{"sha": "s4"}},
			}
		}},
	}
	for _, c := range cases {
		t.Run(c.what, func(t *testing.T) {
			f := stack(t)
			c.setup(f)
			posts, out := f.mirror(t)
			if len(posts) != 0 {
				t.Fatalf("posted %v", posts)
			}
			if !strings.Contains(out, "Nothing to mirror") || !strings.Contains(out, "::notice") {
				t.Fatalf("no notice saying why:\n%s", out)
			}
		})
	}
}

// An API error fails the mirror rather than reading as "nothing to mirror".
func TestAnAPIErrorFails(t *testing.T) {
	f := stack(t)
	delete(f.fixtures, "compare/s3...s4")
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if strings.Contains(r.URL.Path, "/compare/") {
			http.Error(w, "boom", http.StatusBadGateway)
			return
		}
		f.ServeHTTP(w, r)
	}))
	defer srv.Close()
	var out strings.Builder
	err := mirrorOf(srv, &out).mirror(t.Context(), "7")
	if err == nil || !strings.Contains(err.Error(), "502") {
		t.Fatalf("mirror = %v, want the 502\n%s", err, out.String())
	}
}
