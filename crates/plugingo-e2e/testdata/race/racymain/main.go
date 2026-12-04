// Command racymain races on purpose: two goroutines write `n` with nothing
// ordering the writes. The WaitGroup only makes main wait for both, so the race
// detector reports the race and the binary exits non-zero; without `-race` it
// prints 2 and exits 0.
package main

import (
	"fmt"
	"sync"
)

func main() {
	n := 0
	var wg sync.WaitGroup
	for i := 0; i < 2; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			n++
		}()
	}
	wg.Wait()
	fmt.Println(n)
}
