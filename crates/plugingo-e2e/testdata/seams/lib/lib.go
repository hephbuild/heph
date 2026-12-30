// Package lib is imported by cmd, has a test and embeds a file.
package lib

import (
	_ "embed"
	"html"
	"strings"
)

//go:embed greeting.txt
var greeting string

// Greet fills in the embedded greeting.
func Greet(name string) string {
	return strings.ReplaceAll(strings.TrimSpace(greeting), "NAME", html.EscapeString(name))
}
