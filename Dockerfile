# BeengaDB server. Written to be built with:
#   docker build -t beengadb .
# The workflow in .github builds it and runs examples/tour.sql against it. No image is published.

FROM rust:1-bookworm AS build
# aws-lc-rs, under the TLS library, builds its C code with CMake and Clang.
RUN apt-get update && apt-get install -y --no-install-recommends cmake clang && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY engine/ engine/
RUN cd engine && cargo build --release --features server --locked --bin beengad

FROM debian:bookworm-slim
RUN useradd --system --create-home --home-dir /data beenga
COPY --from=build /src/engine/target/release/beengad /usr/local/bin/beengad
COPY docker/start.sh /usr/local/bin/beenga-start
USER beenga
VOLUME /data
EXPOSE 4406
ENTRYPOINT ["/usr/local/bin/beenga-start"]
