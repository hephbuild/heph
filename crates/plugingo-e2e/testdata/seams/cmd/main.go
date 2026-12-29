package main

import (
	"os"

	"example.com/seams/lib"
)

// The variant's ldflags set this twice, and the last one stays.
var who = "nobody"

func main() {
	if _, err := os.Stdout.WriteString(lib.Greet(who) + "\n"); err != nil {
		os.Exit(1)
	}
}
