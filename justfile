default:
    @just --list

unreleased:
    @find changelog.d/ ! -name README.md -type f | xargs cat

run:
    @cargo build --release && ./target/release/tempest-app
