SHELL := bash
.SHELLFLAGS := -euo pipefail -c
.DEFAULT_GOAL := help

.PHONY: help help-all fmt lint test validate build generate release

help: ## One-screen help (make help-all for every target)
	@grep -hE '^(fmt|lint|test|validate|build|generate|release):.*##' $(MAKEFILE_LIST) | awk 'BEGIN {FS = ":.*## "}; {printf "  make %-12s %s\n", $$1, $$2}'
	@echo ""
	@echo "Everything else: make help-all"

help-all: ## Every target with its description
	@grep -hE '^[a-zA-Z0-9_-]+:.*##' $(MAKEFILE_LIST) | awk 'BEGIN {FS = ":.*## "}; {printf "  make %-24s %s\n", $$1, $$2}'

fmt: node_modules/.package-lock.json ## Format code and apply safe linter fixes
	gofmt -w go scripts/generate_cdc_v2_fixtures.go && golangci-lint run --fix ./...
	cd python && ruff format src/ tests/ ../scripts/ && ruff check --fix src/ tests/ ../scripts/
	cd rust && cargo fmt --all
	cd proto && buf format -w
	buf format --config buf.data.yaml -w testdata/schema/test/v1/annotated.proto
	cd testdata/openapi && buf format -w gen/library/v1/library.proto
	cd conformance/proto && buf format -w
	npm run format

test: test-go test-python test-rust test-typescript ## Run all language test suites

validate: validate-static verify-generate coverage-go-cached coverage-python coverage-rust coverage-typescript race-go-cached ## Run the everyday offline gate

build: node_modules/.package-lock.json ## Build every language package and command
	GOFLAGS=-mod=readonly go build ./...
	@tmp="$$(mktemp -d)"; trap 'rm -rf "$$tmp"' EXIT; cd python && uv build --out-dir "$$tmp"
	cd rust && cargo build --workspace --locked
	npm run build

generate: node_modules/.package-lock.json ## Regenerate committed build artifacts
	scripts/generate.sh

release: validate-full ## Create and push the annotated v<VERSION> tag after release guards
	scripts/release.sh

include make/tasks.mk
