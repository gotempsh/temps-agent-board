# The image Temps runs this plugin as. `temps plugin add --build` builds it
# from this directory, after `git submodule update --init --depth 1`.

# The board's UI, built against the console components of the pinned Temps
# checkout.
FROM oven/bun:1.4.2 AS ui
WORKDIR /src
COPY vendor/temps/web vendor/temps/web
RUN cd vendor/temps/web && bun install --frozen-lockfile
COPY web web
RUN cd web && bun install --frozen-lockfile && bun run build

FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY vendor/temps vendor/temps
COPY src src
COPY examples examples
COPY web/index.html web/index.html
COPY --from=ui /src/web/dist web/dist
RUN cargo build --locked --release --bin temps-agent-board

FROM debian:bookworm-slim
# The plugin keeps its database in /data. Mount the service's volume there to
# keep it across deployments.
RUN useradd --system --uid 10001 --no-create-home plugin \
    && mkdir -p /data && chown plugin /data
COPY --from=build /src/target/release/temps-agent-board /usr/local/bin/temps-agent-board
USER plugin
EXPOSE 8080
CMD ["temps-agent-board"]
