FROM rust:1.90.0-bookworm@sha256:3914072ca0c3b8aad871db9169a651ccfce30cf58303e5d6f2db16d1d8a7e58f AS development
RUN rustup component add rustfmt clippy
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY contracts ./contracts
COPY core ./core
COPY drivers ./drivers
COPY transports ./transports
COPY providers ./providers
COPY sources ./sources
COPY patterns ./patterns
COPY scenarios ./scenarios
COPY config/neith.example.toml ./config/neith.example.toml
RUN cargo build --locked --release && cargo test --locked --workspace --no-run
CMD ["cargo", "test", "--locked", "--workspace"]

FROM development AS tests
RUN --network=none cargo test --locked --workspace

FROM tests AS checks
RUN --network=none cargo fmt --all --check && cargo clippy --locked --workspace --all-targets -- -D warnings

FROM debian:bookworm-slim@sha256:3783cc01769c7b2b1b83a5c5ad96c815348e28ed7da68e2e3687004faa906251 AS runtime
COPY --from=development /app/target/release/machinectl /usr/local/bin/machinectl
WORKDIR /app
COPY patterns /app/patterns
COPY scenarios /app/scenarios
ENTRYPOINT ["machinectl"]
CMD ["run"]
