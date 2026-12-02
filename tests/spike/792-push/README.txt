Spike #792: what an Ableton Push 1 sends, for a Push profile in
crates/dsp/src/midi.rs.

Reuses the #420 tool (`../420-mpk`). `make help` lists the targets. Put the
Push in User mode (press User) first, or it keeps its messages to itself.
push.toml will hold the captured map; capture logs (*.jsonl) stay local.
