# Spike #792: what an Ableton Push 1 sends. Reuses the #420 tool, pointed at
# the Push's User port (put the Push in User mode first: press User).

.DEFAULT_GOAL := help

.PHONY: help list monitor learn

TOOL := ../420-mpk
PORT ?= Ableton Push User Port
LOG  ?= capture.jsonl

help: ## Show this help
	@awk 'BEGIN {FS = ":.*## "; printf "Usage: make \033[36m<target>\033[0m\n"} \
		/^[a-zA-Z0-9_-]+:.*## / {printf "  \033[36m%-10s\033[0m %s\n", $$1, $$2}' $(MAKEFILE_LIST)

list: ## List MIDI ports
	$(MAKE) -s -C $(TOOL) list

# Press pads, turn encoders slowly then fast, touch them, press Play and
# stroke the touch strip; Ctrl-C stops; appended to LOG.
monitor: ## Print every message
	$(MAKE) -s -C $(TOOL) monitor PORT="$(PORT)" LOG=$(CURDIR)/$(LOG)
