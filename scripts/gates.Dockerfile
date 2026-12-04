# The Linux gates image: the official Rust image plus what the tests spawn.
FROM rust:1.98
RUN apt-get update -qq && apt-get install -y -qq --no-install-recommends python3 python-is-python3 libasound2-dev pkg-config >/dev/null \
 && rm -rf /var/lib/apt/lists/* \
 && rustup component add clippy rustfmt \
 && git config --system --add safe.directory '*' \
 && git config --system user.email gates@local && git config --system user.name gates
