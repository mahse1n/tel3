FROM public.ecr.aws/docker/library/rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock* ./
COPY src ./src
RUN cargo test --release && cargo build --release

FROM public.ecr.aws/docker/library/debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/tel3 /usr/local/bin/tel3
WORKDIR /work
ENTRYPOINT ["tel3"]
