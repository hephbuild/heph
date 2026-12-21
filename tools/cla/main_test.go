package main

import (
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"strings"
	"testing"
)

const ticked = "- [x] I have read and accept the [heph CLA 1.0](https://github.com/hephbuild/heph/blob/master/CLA.md), for this contribution and my later ones."

type obj = map[string]any

func account(login string) obj { return obj{"login": login, "type": "User"} }
func by(sha, login string) obj { return obj{"sha": sha, "author": account(login)} }
func said_(login, body string) obj {
	return obj{"user": account(login), "body": body}
}

type posted struct{ sha, state, context, description string }

// prs maps a PR number to its author, body, commits and comments. Each PR's
// head is its last commit.
type fakePR struct {
	author   string
	body     any
	commits  []obj
	comments []obj
	head     string
	total    int
}

// check runs the program against a fake GitHub and returns what it posted.
func check(t *testing.T, number string, prs map[int]fakePR) ([]posted, error) {
	t.Helper()
	var posts []posted
	page := func(r *http.Request, items []obj) []obj {
		var p int
		fmt.Sscan(r.URL.Query().Get("page"), &p)
		lo := min((p-1)*perPage, len(items))
		return append([]obj{}, items[lo:min(lo+perPage, len(items))]...)
	}
	mux := http.NewServeMux()
	reply := func(w http.ResponseWriter, v any) { json.NewEncoder(w).Encode(v) }
	var open []obj
	for n, pr := range prs {
		head := pr.head
		if head == "" {
			head = pr.commits[len(pr.commits)-1]["sha"].(string)
		}
		body := obj{"number": n, "body": pr.body, "user": account(pr.author),
			"commits": max(pr.total, len(pr.commits)), "head": obj{"sha": head}}
		open = append(open, body)
		mux.HandleFunc(fmt.Sprintf("GET /repos/o/r/pulls/%d", n), func(w http.ResponseWriter, r *http.Request) { reply(w, body) })
		mux.HandleFunc(fmt.Sprintf("GET /repos/o/r/pulls/%d/commits", n), func(w http.ResponseWriter, r *http.Request) { reply(w, page(r, pr.commits)) })
		mux.HandleFunc(fmt.Sprintf("GET /repos/o/r/issues/%d/comments", n), func(w http.ResponseWriter, r *http.Request) { reply(w, page(r, pr.comments)) })
	}
	mux.HandleFunc("GET /repos/o/r/pulls", func(w http.ResponseWriter, r *http.Request) { reply(w, page(r, open)) })
	mux.HandleFunc("POST /repos/o/r/statuses/{sha}", func(w http.ResponseWriter, r *http.Request) {
		var b map[string]string
		if err := json.NewDecoder(r.Body).Decode(&b); err != nil {
			t.Error(err)
		}
		posts = append(posts, posted{r.PathValue("sha"), b["state"], b["context"], b["description"]})
		w.WriteHeader(http.StatusCreated)
	})
	srv := httptest.NewServer(mux)
	defer srv.Close()
	c := &checker{
		gh:     &github{api: srv.URL, repo: "o/r", token: "tok", client: srv.Client()},
		exempt: []string{"owner"}, tools: []string{"claude"}, out: io.Discard,
	}
	err := c.run(t.Context(), number)
	return posts, err
}

func TestWhoMustAccept(t *testing.T) {
	bot := obj{"sha": "b1", "author": obj{"login": "some-app[bot]", "type": "Bot"}}
	var chatter []obj
	for range perPage {
		chatter = append(chatter, said_("bob", "hello"))
	}
	for name, tc := range map[string]struct {
		pr   fakePR
		want string // "" accepts; otherwise part of the failure's description
	}{
		"the owner needs no acceptance":              {fakePR{author: "owner", commits: []obj{by("s", "owner")}}, ""},
		"logins are case-insensitive":                {fakePR{author: "Owner", commits: []obj{by("s", "OWNER")}}, ""},
		"no box at all":                              {fakePR{author: "ann", commits: []obj{by("s", "ann")}}, "Missing: @ann"},
		"box ticked":                                 {fakePR{author: "ann", body: ticked, commits: []obj{by("s", "ann")}}, ""},
		"author comments instead":                    {fakePR{author: "ann", commits: []obj{by("s", "ann")}, comments: []obj{said_("ann", phrase)}}, ""},
		"someone else's comment is not the author's": {fakePR{author: "ann", commits: []obj{by("s", "ann")}, comments: []obj{said_("bob", phrase)}}, "Missing: @ann"},
		"the box speaks for the PR's author only":    {fakePR{author: "ann", body: ticked, commits: []obj{by("s1", "ann"), by("s2", "bob")}}, "Missing: @bob"},
		"a second committer comments":                {fakePR{author: "ann", body: ticked, commits: []obj{by("s1", "ann"), by("s2", "bob")}, comments: []obj{said_("bob", phrase)}}, ""},
		"the owner's PR with someone's commit":       {fakePR{author: "owner", body: ticked, commits: []obj{by("s1", "bob"), by("s2", "owner")}}, "Missing: @bob"},
		"a PR author with no commit in it":           {fakePR{author: "ann", commits: []obj{by("s", "owner")}}, "Missing: @ann"},
		"tools are the PR author's to answer for":    {fakePR{author: "owner", commits: []obj{by("s", "claude"), bot}}, ""},
		"a tool's commit doesn't cover its user":     {fakePR{author: "ann", commits: []obj{by("s", "claude")}}, "Missing: @ann"},
		"an unlinked email":                          {fakePR{author: "ann", body: ticked, commits: []obj{{"sha": "0123456789abcdef", "author": nil}}}, "012345678's email"},
		"more commits than GitHub lists":             {fakePR{author: "ann", body: ticked, commits: []obj{by("s", "ann")}, total: 251}, "Over 250 commits"},
		"acceptance on the second page":              {fakePR{author: "ann", commits: []obj{by("s", "ann")}, comments: append(chatter, said_("ann", phrase))}, ""},
	} {
		t.Run(name, func(t *testing.T) {
			posts, err := check(t, "5", map[int]fakePR{5: tc.pr})
			if err != nil || len(posts) != 1 {
				t.Fatalf("posts %v, err %v", posts, err)
			}
			got := posts[0]
			if got.context != "CLA" {
				t.Errorf("context %q", got.context)
			}
			if tc.want == "" && got.state != "success" {
				t.Errorf("got %+v, want success", got)
			}
			if tc.want != "" && (got.state != "failure" || !strings.Contains(got.description, tc.want)) {
				t.Errorf("got %+v, want a failure with %q", got, tc.want)
			}
		})
	}
}

func TestWhatCountsAsAcceptance(t *testing.T) {
	unticked := strings.Replace(ticked, "[x]", "[ ]", 1)
	for name, tc := range map[string]struct {
		body string
		want bool
	}{
		"ticked":                {ticked, true},
		"capital X, web editor": {"## CLA\r\n\r\n" + strings.Replace(ticked, "[x]", "[X]", 1) + "\r\n", true},
		"unticked":              {unticked, false},
		"another box ticked":    {"- [x] tests\n" + unticked, false},
		"in an HTML comment":    {"<!--\n" + ticked + "\n-->", false},
		"in an unclosed one":    {"<!--\n" + ticked, false},
		"in a code block":       {"```\n" + ticked + "\n```", false},
		"after a code block":    {"```\nx\n```\n" + ticked, true},
		"quoted":                {"> " + ticked, false},
		"reworded":              {strings.Replace(ticked, "accept", "do not accept", 1), false},
		"with a rider":          {ticked + " Except section 2.", false},
		"another version":       {strings.Replace(ticked, "CLA 1.0", "CLA 0.9", 1), false},
		"another document":      {strings.Replace(ticked, "hephbuild/heph", "ann/heph", 1), false},
		"empty":                 {"", false},
	} {
		if got := ticksBox(tc.body); got != tc.want {
			t.Errorf("box, %s: got %v", name, got)
		}
	}
	for name, tc := range map[string]struct {
		body string
		want bool
	}{
		"exact":            {phrase, true},
		"case and period":  {strings.ToLower(phrase) + ".\r\n", true},
		"among other text": {"Sorry, missed that!\n\n" + phrase + "\n", true},
		"quoting the bot":  {"> " + phrase + "\n\nwhat is this?", false},
		"negated":          {"I don't think " + phrase, false},
		"with a rider":     {phrase + ", except section 2", false},
	} {
		if got := saysPhrase(tc.body); got != tc.want {
			t.Errorf("comment, %s: got %v", name, got)
		}
	}
}

// The template and the program must agree on the line, or nobody can accept.
func TestTheTemplatesBoxIsTheOneRead(t *testing.T) {
	b, err := os.ReadFile("../../.github/pull_request_template.md")
	if err != nil {
		t.Fatal(err)
	}
	if ticksBox(string(b)) {
		t.Error("the template arrives ticked")
	}
	if n := strings.Count(string(b), "- [ ] "); n != 1 {
		t.Fatalf("%d boxes in the template, want 1", n)
	}
	if !ticksBox(strings.Replace(string(b), "[ ]", "[x]", 1)) {
		t.Error("ticking the template's box is not read as acceptance")
	}
}

// People accept a version by number, so the number must be the document's, and
// CONTRIBUTING.md must quote the comment that works.
func TestTheVersionIsTheDocuments(t *testing.T) {
	for file, want := range map[string]string{
		"../../CLA.md":          "\nVersion " + version + "\n",
		"../../CONTRIBUTING.md": "`" + phrase + "`",
	} {
		b, err := os.ReadFile(file)
		if err != nil {
			t.Fatal(err)
		}
		if !strings.Contains(string(b), want) {
			t.Errorf("%s does not say %q", file, want)
		}
	}
}

func TestAPushDuringTheCheckPostsNothing(t *testing.T) {
	posts, err := check(t, "5", map[int]fakePR{5: {author: "owner", commits: []obj{by("old", "owner")}, head: "new"}})
	if err == nil || len(posts) != 0 {
		t.Fatalf("posts %v, err %v", posts, err)
	}
}

func TestNoNumberChecksEveryOpenPR(t *testing.T) {
	posts, err := check(t, "", map[int]fakePR{
		1: {author: "owner", commits: []obj{by("s1", "owner")}},
		2: {author: "ann", commits: []obj{by("s2", "ann")}},
		3: {author: "owner", commits: []obj{by("old", "owner")}, head: "new"},
	})
	if err == nil || !strings.Contains(err.Error(), "#3") {
		t.Errorf("err %v, want #3's", err)
	}
	states := map[string]string{}
	for _, p := range posts {
		states[p.sha] = p.state
	}
	if len(posts) != 2 || states["s1"] != "success" || states["s2"] != "failure" {
		t.Errorf("posts %v", posts)
	}
}

func TestDescriptionFitsGitHubsLimit(t *testing.T) {
	var commits []obj
	for i := range 30 {
		commits = append(commits, by(fmt.Sprint("s", i), fmt.Sprint("contributor-", i)))
	}
	posts, err := check(t, "5", map[int]fakePR{5: {author: "ann", commits: commits}})
	if err != nil || len(posts) != 1 {
		t.Fatalf("posts %v, err %v", posts, err)
	}
	d := posts[0].description
	if n := len([]rune(d)); n > 140 || !strings.Contains(d, phrase) {
		t.Errorf("%d characters: %s", n, d)
	}
}
