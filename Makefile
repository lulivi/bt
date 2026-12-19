# SPDX-FileCopyrightText: 2026 Lorena Jiménez, Luis Liñán
# SPDX-License-Identifier: MIT

.PHONY: run check build-release deploy deploy-app deploy-bot logs docker-run

DEPLOY_HOST ?= bt
DEPLOY_TARGET ?= aarch64-unknown-linux-musl
RELEASE_BIN := target/$(DEPLOY_TARGET)/release/bt
DOCKER_TARGET := $(subst arm64,aarch64,$(shell uname -m))-unknown-linux-musl
DATA_DIR ?= ./data

# Files that need no SPDX header. The [-] in the check keeps the Makefile from matching itself.
NO_HEADER := ':!*.md' ':!*.lock' ':!*.png' ':!LICENSE' ':!.gitignore'

run:
	cargo run

check:
	cargo fmt --check
	cargo clippy --all-targets -- -D warnings
	cargo test
	shellcheck tests/*.sh deploy/*.sh
	actionlint
	@echo "Checking SPDX headers"
	@git rev-parse --is-inside-work-tree >/dev/null
	@missing=$$(for tag in 'SPDX[-]FileCopyrightText:' 'SPDX[-]License-Identifier:'; do \
		git grep -L "$$tag" -- $(NO_HEADER); done | sort -u); \
	[ -z "$$missing" ] || { echo "Missing SPDX header:"; echo "$$missing"; exit 1; }

build-release:
	cargo build --release --target $(DEPLOY_TARGET)

deploy: deploy-app deploy-bot

deploy-app: build-release
	ssh $(DEPLOY_HOST) 'mkdir -p ~/.local/bin ~/.local/share/bt ~/.config/systemd/user'
	scp $(RELEASE_BIN) $(DEPLOY_HOST):.local/bin/bt.new
	scp deploy/bt.service $(DEPLOY_HOST):.config/systemd/user/bt.service
	ssh $(DEPLOY_HOST) 'mv ~/.local/bin/bt.new ~/.local/bin/bt'
	ssh $(DEPLOY_HOST) 'systemctl --user daemon-reload && systemctl --user enable bt && { systemctl --user reset-failed bt; systemctl --user restart bt; }'

deploy-bot:
	ssh $(DEPLOY_HOST) 'mkdir -p ~/.local/bin ~/.config/systemd/user'
	scp deploy/bt-bot.sh $(DEPLOY_HOST):.local/bin/bt-bot.new
	scp deploy/bt-bot.service $(DEPLOY_HOST):.config/systemd/user/bt-bot.service
	ssh $(DEPLOY_HOST) 'chmod +x ~/.local/bin/bt-bot.new && mv ~/.local/bin/bt-bot.new ~/.local/bin/bt-bot'
	ssh $(DEPLOY_HOST) 'systemctl --user daemon-reload && systemctl --user enable bt-bot && systemctl --user restart bt-bot'

logs:
	ssh $(DEPLOY_HOST) 'journalctl --user-unit bt -f'

docker-run:
	cargo build --release --target $(DOCKER_TARGET)
	docker build --build-arg TARGET=$(DOCKER_TARGET) -t bt:dev .
	mkdir -p $(DATA_DIR)
	docker run --rm -p 127.0.0.1:3000:3000 -e BT_CONFIG -v $(abspath $(DATA_DIR)):/data --user "$$(id -u):$$(id -g)" bt:dev
