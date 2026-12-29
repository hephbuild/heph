// Package lib is imported by cmd, has a test and a generated source, and embeds a
// file.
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
	return strings.ReplaceAll(strings.TrimSpace(greeting), place, html.EscapeString(name))
}
