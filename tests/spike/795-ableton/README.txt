Spike #795: what Ableton Live sends as a clock master, for MIDI clock in.

Reuses the #420 tool (`../420-mpk`); `make help` lists the targets and
`make -C ../420-mpk stats LOG=...` gives the clock rate and jitter of a capture.
Live needs a virtual port to send to: enable the IAC Driver (Audio MIDI Setup,
MIDI Studio, IAC Driver, "Device is online"), then in Live: Preferences,
Link/Tempo/MIDI, Output "IAC Driver Bus 1", Sync on. PORT matches part of the
name (default IAC). Capture logs (*.jsonl) stay local.
