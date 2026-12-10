# Builds the ClownNotes server together with the browser app it serves.
#
#   docker build -t clownnotes .
#   docker run -d --name clownnotes -p 8787:8787 -v clownnotes-data:/data \
#     -e CLOWN_ADMIN_USER=admin -e CLOWN_ADMIN_PASSWORD='choose-a-password' clownnotes

FROM rust:1-bookworm AS build
# Must match the wasm-bindgen version in Cargo.lock.
RUN cargo install wasm-bindgen-cli --version 0.2.130 --locked
WORKDIR /src
COPY . .
RUN cargo build --release -p clown-server
RUN ./scripts/build-web.sh --dist

FROM debian:bookworm-slim
RUN useradd --system --create-home --home-dir /data clown
COPY --from=build /src/target/release/clown-server /usr/local/bin/clown-server
COPY --from=build /src/web /srv/web
COPY --from=build /src/LICENSE /usr/share/doc/clownnotes/LICENSE
ENV CLOWN_BIND=0.0.0.0:8787 CLOWN_DATA_DIR=/data CLOWN_WEB_DIR=/srv/web
USER clown
VOLUME /data
EXPOSE 8787
CMD ["clown-server"]
