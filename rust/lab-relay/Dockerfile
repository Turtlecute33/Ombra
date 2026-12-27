# The far end of the LAN lab of Ombra: one static program on an empty image. No shell, no package manager, no root.
# "scripts/lab.zsh relay" makes the build folder: this file, compose.yaml, and src/ with lab-relay, quinn-proto and
# obscura-core/src/test_relay/exit.rs at the same places as in rust/ of the repo.

FROM rust:1.89.0-alpine@sha256:4b800f2e72e04be908e5f634c504c741bd943b763d1d8ad7b096cc340e1b5b46 AS build
# ring and aws-lc have C code. aws-lc is not in the program: it comes with the API crate, which has the fragment code.
RUN apk add --no-cache musl-dev linux-headers cmake make g++
WORKDIR /src
COPY src .
# --locked: only the crates of Cargo.lock, with its checksums. Their versions are those of the core.
RUN cd lab-relay && cargo build --release --locked && cp target/release/ombra-lab-relay /relay

FROM scratch
COPY --from=build /relay /relay
USER 65532:65532
# The build stops here if the program needs a library that the empty image does not have.
RUN ["/relay", "check"]
ENTRYPOINT ["/relay"]
