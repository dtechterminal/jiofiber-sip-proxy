FROM rust:1.95-bookworm AS build

ARG TARGETARCH
RUN test "$TARGETARCH" = amd64 \
    && apt-get update \
    && apt-get install -y --no-install-recommends clang libclang-dev libopencore-amrnb-dev libopencore-amrwb-dev libvo-amrwbenc-dev libopus-dev libssl-dev pkg-config curl unzip \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app
COPY scripts/fetch-evs.sh ./scripts/
RUN scripts/fetch-evs.sh
COPY Cargo.toml Cargo.lock build.rs ./
COPY evs ./evs
COPY src ./src
RUN cargo build --locked --release --target x86_64-unknown-linux-gnu \
    && for lib in libopencore-amrnb.so.0 libopencore-amrwb.so.0 libvo-amrwbenc.so.0 libopus.so.0; do \
         install -Dm755 /usr/lib/x86_64-linux-gnu/$lib /out/$lib; done

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /app/target/x86_64-unknown-linux-gnu/release/jiofiber-sip-proxy /usr/local/bin/jiofiber-sip-proxy
COPY --from=build /out/ /usr/lib/x86_64-linux-gnu/
COPY --from=build /usr/share/doc/libopencore-amrnb0/copyright /usr/share/doc/libopencore-amrnb0/copyright
COPY --from=build /usr/share/doc/libopencore-amrwb0/copyright /usr/share/doc/libopencore-amrwb0/copyright
COPY --from=build /usr/share/doc/libvo-amrwbenc0/copyright /usr/share/doc/libvo-amrwbenc0/copyright
COPY --from=build /usr/share/doc/libopus0/copyright /usr/share/doc/libopus0/copyright
EXPOSE 5061/udp 52000/udp
ENTRYPOINT ["/usr/local/bin/jiofiber-sip-proxy"]
