test:: test-scripts

.PHONY: test-scripts
test-scripts: ## Run the shell script test suites in scripts/tests
	@for t in scripts/tests/*.test.sh; do "$$t" || exit 1; done

lint:: lint-deploy

.PHONY: lint-deploy
lint-deploy: ## Check compose ports bind 127.0.0.1, Helm has no repeated keys and dashboard PromQL parses
	scripts/lint-deploy.sh
