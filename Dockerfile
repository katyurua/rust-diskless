FROM rust:1.83-alpine AS builder
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml ./
COPY src ./src
RUN cargo build --release

FROM alpine:3.20
RUN apk add --no-cache \
    qemu-img \
    qemu-tools \
    scsi-tgt \
    scsi-tgt-openrc \
    curl \
    ca-certificates \
    tzdata \
    iproute2 \
    util-linux

WORKDIR /app
COPY --from=builder /src/target/release/rust-diskless /usr/local/bin/rust-diskless
COPY config.example.toml /etc/rust-diskless/config.toml

RUN mkdir -p /var/lib/rust-diskless/images \
    /var/lib/rust-diskless/tftp \
    /var/lib/rust-diskless/logs \
    /dev/shm/rust-diskless

EXPOSE 67/udp 69/udp 4011/udp 3260/tcp 8080/tcp
ENTRYPOINT ["/usr/local/bin/rust-diskless", "--config", "/etc/rust-diskless/config.toml"]
