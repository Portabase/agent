# =========================
# MySQL client tools
# =========================
FROM mysql:8.4 AS mysql-client-tools
RUN mkdir -p /mysql-exports/bin /mysql-exports/lib \
    && cp /usr/bin/mysqldump /mysql-exports/bin/ \
    && find /usr/lib -name "libmysqlclient.so.21*" -exec cp {} /mysql-exports/lib/ \;

# =========================
# Base image (shared)
# =========================
FROM rust:1.98 AS base

RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y curl ca-certificates \
    && curl -fsSL https://www.postgresql.org/media/keys/ACCC4CF8.asc -o /etc/apt/trusted.gpg.d/pgdg.asc \
    && echo "deb https://apt.postgresql.org/pub/repos/apt trixie-pgdg main" > /etc/apt/sources.list.d/pgdg.list

RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y \
    pkg-config \
    libssl-dev \
    tzdata \
    redis-server \
    ca-certificates \
    libpq5 \
    libedit2 \
    libreadline8 \
    libncurses6 \
    zlib1g \
    curl \
    mariadb-client \
    sqlite3 \
    redis-tools \
    valkey \
    firebird3.0-utils \
    && apt-get clean \
    && rm -rf /var/lib/apt/lists/*

ENV DOTNET_ROOT=/usr/local/dotnet
RUN curl -sSL https://dot.net/v1/dotnet-install.sh -o /tmp/dotnet-install.sh \
    && chmod +x /tmp/dotnet-install.sh \
    && /tmp/dotnet-install.sh --channel 8.0 --install-dir /usr/local/dotnet \
    && rm /tmp/dotnet-install.sh \
    && /usr/local/dotnet/dotnet tool install --global microsoft.sqlpackage

ENV PATH="$PATH:/usr/local/dotnet:/root/.dotnet/tools"

RUN ARCH=$(uname -m | sed 's/x86_64/amd64/;s/aarch64/arm64/') \
    && curl -sSL "https://github.com/microsoft/go-sqlcmd/releases/latest/download/sqlcmd-linux-${ARCH}.tar.bz2" \
       | tar -xjf - -C /usr/local/bin sqlcmd \
    && chmod +x /usr/local/bin/sqlcmd

# =========================
# rclone (all storage backends)
# =========================
ARG RCLONE_VERSION=1.75.1
RUN ARCH=$(dpkg --print-architecture) \
    && curl -fsSL -o /tmp/rclone.deb "https://downloads.rclone.org/v${RCLONE_VERSION}/rclone-v${RCLONE_VERSION}-linux-${ARCH}.deb" \
    && dpkg -i /tmp/rclone.deb \
    && rm /tmp/rclone.deb

# =========================
# restic (Snapshots mode)
# =========================
ARG RESTIC_VERSION=0.19.1
RUN ARCH=$(dpkg --print-architecture) \
    && curl -fsSL -o /tmp/restic.bz2 "https://github.com/restic/restic/releases/download/v${RESTIC_VERSION}/restic_${RESTIC_VERSION}_linux_${ARCH}.bz2" \
    && bzip2 -d /tmp/restic.bz2 \
    && install -m 0755 /tmp/restic /usr/local/bin/restic \
    && rm /tmp/restic \
    && restic version

# =========================
# Supabase CLI (Supabase dumps)
# =========================
ARG SUPABASE_CLI_VERSION=3.5.0
RUN ARCH=$(dpkg --print-architecture) \
    && curl -fsSL -o /tmp/supabase.tar.gz "https://github.com/supabase/cli/releases/download/v${SUPABASE_CLI_VERSION}/supabase_${SUPABASE_CLI_VERSION}_linux_${ARCH}.tar.gz" \
    && tar -xzf /tmp/supabase.tar.gz -C /usr/local/bin supabase \
    && rm /tmp/supabase.tar.gz \
    && supabase --version

ARG TARGETARCH

# =========================
# PostgreSQL client binaries
# =========================

COPY assets/tools/${TARGETARCH}/postgresql/ /tmp/pg/

RUN for dir in /tmp/pg/postgresql-*; do \
        major=${dir##*-}; \
        mkdir -p /usr/lib/postgresql/$major; \
        cp -r $dir/bin /usr/lib/postgresql/$major/; \
    done && \
    rm -rf /tmp/pg && \
    chmod +x /usr/lib/postgresql/*/bin/*


# =========================
# MongoDB client binaries
# =========================
COPY assets/tools/${TARGETARCH}/mongodb/ /usr/local/mongodb/
RUN chmod +x /usr/local/mongodb/bin/*

# =========================
# MySQL real mysqldump binary
# =========================
COPY --from=mysql-client-tools /mysql-exports/bin/mysqldump /usr/local/bin/mysqldump
COPY --from=mysql-client-tools /mysql-exports/lib/ /usr/local/lib/
RUN chmod +x /usr/local/bin/mysqldump && ldconfig

WORKDIR /app

# =========================
# Development image
# =========================
FROM base AS dev

RUN cargo install cargo-watch
RUN cargo install grcov --locked

COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo "fn main() {}" > src/main.rs
RUN cargo build
RUN rm -rf src

COPY entrypoint.sh /entrypoint.sh
RUN chmod +x /entrypoint.sh

CMD ["/entrypoint.sh"]

# =========================
# Builder (production)
# =========================
FROM base AS builder

COPY . .
RUN cargo build --release

RUN echo "APP_VERSION=$(cargo pkgid | awk -F# '{print $2}')" > /app/version.env

# =========================
# Runtime (production)
# =========================
FROM ubuntu:24.04 AS prod

RUN apt-get update && apt-get install -y curl ca-certificates \
    && curl -fsSL https://www.postgresql.org/media/keys/ACCC4CF8.asc -o /etc/apt/trusted.gpg.d/pgdg.asc \
    && echo "deb https://apt.postgresql.org/pub/repos/apt noble-pgdg main" > /etc/apt/sources.list.d/pgdg.list

RUN apt-get update && apt-get install -y \
    redis-server \
    ca-certificates \
    tzdata \
    libpq5 \
    libedit2 \
    libreadline8 \
    libncurses6 \
    zlib1g \
    curl \
    bzip2 \
    mariadb-client \
    sqlite3 \
    redis-tools \
    valkey \
    firebird3.0-utils \
    tini \
    && rm -rf /var/lib/apt/lists/*

ARG RCLONE_VERSION=1.75.1
RUN ARCH=$(dpkg --print-architecture) \
    && curl -fsSL -o /tmp/rclone.deb "https://downloads.rclone.org/v${RCLONE_VERSION}/rclone-v${RCLONE_VERSION}-linux-${ARCH}.deb" \
    && dpkg -i /tmp/rclone.deb \
    && rm /tmp/rclone.deb

# =========================
# restic (Snapshots mode)
# =========================
ARG RESTIC_VERSION=0.19.1
RUN ARCH=$(dpkg --print-architecture) \
    && curl -fsSL -o /tmp/restic.bz2 "https://github.com/restic/restic/releases/download/v${RESTIC_VERSION}/restic_${RESTIC_VERSION}_linux_${ARCH}.bz2" \
    && bzip2 -d /tmp/restic.bz2 \
    && install -m 0755 /tmp/restic /usr/local/bin/restic \
    && rm /tmp/restic \
    && restic version

ENV DOTNET_ROOT=/usr/local/dotnet
RUN curl -sSL https://dot.net/v1/dotnet-install.sh -o /tmp/dotnet-install.sh \
    && chmod +x /tmp/dotnet-install.sh \
    && /tmp/dotnet-install.sh --channel 8.0 --runtime dotnet --install-dir /usr/local/dotnet \
    && rm /tmp/dotnet-install.sh

WORKDIR /app

RUN groupadd --gid 10001 portabase \
    && useradd --uid 10001 --gid portabase --create-home portabase \
    && install -d -o portabase -g portabase /config /var/locks /var/log/app \
    && install -d -m 0700 -o portabase -g portabase /var/lib/portabase/redis

COPY --from=builder /app/target/release/app /usr/local/bin/app
COPY --from=builder /app/version.env /app/version.env
COPY --chmod=0755 entrypoint.sh /entrypoint.sh

COPY --from=base /usr/lib/postgresql/ /usr/lib/postgresql/
COPY --from=base /usr/local/mongodb/bin/ /usr/local/mongodb/bin/
COPY --from=base /usr/local/bin/supabase /usr/local/bin/supabase
COPY --from=base /root/.dotnet/tools/ /opt/sqlpackage/
COPY --from=mysql-client-tools /mysql-exports/bin/mysqldump /usr/local/bin/mysqldump
COPY --from=mysql-client-tools /mysql-exports/lib/ /usr/local/lib/
RUN chmod +x /usr/local/bin/mysqldump && ldconfig

ENV PATH="$PATH:/usr/local/dotnet:/opt/sqlpackage"
ENV APP_ENV=production

ENTRYPOINT ["/usr/bin/tini", "-s", "--"]
CMD ["/entrypoint.sh"]
