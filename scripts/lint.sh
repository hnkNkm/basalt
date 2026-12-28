#!/bin/sh
# Formatting + clippy for every crate with its real target. CI (step 5) will
# call this; scripts/test.sh deliberately does not.
set -eu
cd "$(dirname "$0")/.."

export RUSTC_BOOTSTRAP=1
export RUST_TARGET_PATH="$PWD/kernel:$PWD/user"
HOST=$(rustc -vV | sed -n 's/^host: //p')

cargo fmt --all --check
(cd examples/hello-sdk && env -u RUST_TARGET_PATH cargo fmt --check)
(cd examples/hello-sdk && env -u RUST_TARGET_PATH cargo clippy --release --target x86_64-user -- -D warnings)
cargo clippy --release -p boot --target x86_64-unknown-uefi -- -D warnings
cargo clippy --release -p kernel --target x86_64-os -- -D warnings
cargo clippy --release -p ulib --target x86_64-user -- -D warnings
cargo clippy --release -p user --target x86_64-user -- -D warnings
cargo clippy -Zbuild-std= --target "$HOST" -p common -- -D warnings
cargo clippy -Zbuild-std= --target "$HOST" -p kcore --tests -- -D warnings
cargo clippy -Zbuild-std= --target "$HOST" -p tls --tests -- -D warnings
cargo clippy --release -p tls --target x86_64-user -- -D warnings
