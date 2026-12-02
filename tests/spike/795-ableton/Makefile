# Spike #795: what Ableton Live sends as a clock master. Reuses the #420 tool, pointed at
# the port Live sends its clock to; PORT matches part of the name.

.DEFAULT_GOAL := help

.PHONY: help list monitor

TOOL := ../420-mpk
PORT ?= IAC
LOG  ?= capture.jsonl

help: ## Show this help
	@awk 'BEGIN {FS = ":.*## "; printf "Usage: make \033[36m<target>\033[0m\n"} \
		/^[a-zA-Z0-9_-]+:.*## / {printf "  \033[36m%-10s\033[0m %s\n", $$1, $$2}' $(MAKEFILE_LIST)

list: ## List MIDI ports
	$(MAKE) -s -C $(TOOL) list

# Live plays: Start, 24 clocks per beat, Stop. Ctrl-C stops; appended to LOG.
monitor: ## Print every message
	$(MAKE) -s -C $(TOOL) monitor PORT="$(PORT)" LOG=$(CURDIR)/$(LOG)
