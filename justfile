set shell := ["bash", "-e", "-u", "-o", "pipefail", "-c"]

export PATH := env("HOME") + "/.local/share/mise/shims:" + env("HOME") + "/.local/bin:" + env("PATH")

default: check

check: fmt-check clippy deny test

fmt:
    cargo fmt --all

fmt-check:
    cargo fmt --all -- --check

clippy:
    cargo clippy --all-targets --locked -- -D warnings

deny:
    cargo deny -L error check

test:
    cargo test --locked

check-branch:
    @branch="$(git symbolic-ref --short HEAD 2>/dev/null || true)"; \
    if [ "$branch" = "main" ] && [ "${ALLOW_MAIN_COMMIT:-0}" != "1" ]; then \
        echo "Refusing direct commit to main. Use a feature branch and open a PR (or set ALLOW_MAIN_COMMIT=1)." >&2; \
        exit 1; \
    fi

pre-commit: fmt-check clippy deny test

pre-push: check

install-hooks:
    @git config --unset core.hooksPath 2>/dev/null || true
    lefthook install
    @echo "Lefthook git hooks installed."
