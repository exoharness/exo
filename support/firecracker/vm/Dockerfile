# syntax=docker/dockerfile:1.7
# Image whose root filesystem the VM runs. It must be Debian 13 and provide
# firecracker-vm-service, which gets a writable disk at /dev/vdb, and
# firecracker-vm-health, which exits 0 while that service works.
ARG BASE_IMAGE=exo

FROM rust:1.95-trixie AS rust
RUN apt-get update && apt-get install -y --no-install-recommends clang cmake cpio lld && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates crates
COPY examples/self-improving-agent examples/self-improving-agent
COPY support/firecracker/*.sh support/firecracker/
ENV CARGO_BUILD_JOBS=8 CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0

FROM rust AS build
RUN --mount=type=cache,target=/usr/local/cargo/registry --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/target \
    mkdir /out \
    && support/firecracker/build-initramfs.sh \
      --guest-runtime "$(support/firecracker/build-guest.sh)" --output /out/exo-firecracker-initramfs.cpio \
    && cargo build --locked --package exoharness --features firecracker --example firecracker-bridge \
    && cp target/debug/examples/firecracker-bridge /out/

FROM rust AS build-tests
RUN --mount=type=cache,target=/usr/local/cargo/registry --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/target \
    mkdir /out \
    && cargo test --locked --package exoharness --features firecracker --lib --no-run \
      --message-format=json-render-diagnostics > /tmp/build.jsonl \
    && cp "$(sed -n '/"name":"exoharness"/s/.*"executable":"\([^"]*\)".*/\1/p' /tmp/build.jsonl)" /out/exoharness-tests

FROM scratch AS tests
COPY --from=build-tests /out /

FROM debian:trixie-slim AS firecracker
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl && rm -rf /var/lib/apt/lists/*
COPY support/firecracker/bundle.env /
RUN . /bundle.env && mkdir /out && cd /tmp \
    && release="v${FIRECRACKER_VERSION}-aarch64" \
    && curl --fail --location --retry 3 --output firecracker.tgz \
      "https://github.com/firecracker-microvm/firecracker/releases/download/v${FIRECRACKER_VERSION}/firecracker-${release}.tgz" \
    && curl --fail --location --retry 3 --output /out/vmlinux \
      "https://s3.amazonaws.com/spec.ccfc.min/firecracker-ci/${FIRECRACKER_KERNEL_BUILD}/aarch64/vmlinux-${FIRECRACKER_KERNEL_VERSION}" \
    && printf '%s  %s\n' "$FIRECRACKER_AARCH64_SHA256" firecracker.tgz "$FIRECRACKER_KERNEL_AARCH64_SHA256" /out/vmlinux \
      | sha256sum --check --strict \
    && tar -xzf firecracker.tgz \
    && install -m 0755 "release-${release}/firecracker-${release}" /out/firecracker \
    && install -m 0755 "release-${release}/jailer-${release}" /out/jailer

FROM debian:trixie-slim AS exo
RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates e2fsprogs git iproute2 iptables nftables procps python3 util-linux xfsprogs \
    && rm -rf /var/lib/apt/lists/* && mkdir -p /var/lib/exo
COPY --from=firecracker /out/firecracker /out/jailer /usr/local/bin/
COPY --from=firecracker /out/vmlinux /usr/local/share/exo-firecracker/
COPY --from=build /out/exo-firecracker-initramfs.cpio /usr/local/share/exo-firecracker/
COPY --from=build /out/firecracker-bridge /usr/local/bin/
COPY --chmod=0755 support/firecracker/vm/service.sh /usr/local/bin/firecracker-vm-service
COPY --chmod=0755 support/firecracker/vm/health.sh /usr/local/bin/firecracker-vm-health

FROM debian:trixie-slim AS kernel
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends initramfs-tools zstd \
    && printf '%s\n' virtio_pci virtio_blk virtio_console squashfs >> /etc/initramfs-tools/modules \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends linux-image-arm64 \
    && mkdir /out && cp /boot/vmlinuz-6.12.* /out/kernel && cp /boot/initrd.img-6.12.* /out/initrd

FROM ${BASE_IMAGE} AS vm
RUN apt-get update && apt-get install -y --no-install-recommends iproute2 klibc-utils kmod socat \
    && rm -rf /var/lib/apt/lists/*
COPY --from=kernel /usr/lib/modules /usr/lib/modules
COPY --chmod=0755 support/firecracker/vm/init.sh /sbin/firecracker-vm-init
COPY --chmod=0755 support/firecracker/vm/exec.sh /sbin/firecracker-vm-exec

FROM debian:trixie-slim AS disk
RUN apt-get update && apt-get install -y --no-install-recommends squashfs-tools && rm -rf /var/lib/apt/lists/*
RUN --mount=type=bind,from=vm,target=/vm mkdir /out \
    && mksquashfs /vm /out/root.squashfs -comp zstd -quiet -no-progress \
      -p '/etc/resolv.conf s 777 0 0 /run/resolv.conf'

FROM scratch
COPY --from=kernel /out /
COPY --from=disk /out /
