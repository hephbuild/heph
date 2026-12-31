package embedmixed

import _ "embed"

// Plain go_src static embed (file on disk, no target).
//go:embed resources/setup_network.sh
var Script string

// go_embed_src lane embed (generated bundle, kept out of golist).
//go:embed ui_dist/index.html
var Index string

func Get() string { return Script + Index }
