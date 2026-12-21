# sqlite-everything: multi-stage image that builds the loadable SQLite
# extension and packages it with the sqlite3 CLI.
#
# Build (from the repository root):
#   docker build -f docker/Dockerfile -t sqlite-everything .
#
# Run:
#   docker run --rm sqlite-everything "select slugify('A B');"

# ---------- Build stage ----------
FROM debian:bookworm-slim AS builder

# Toolchain prerequisites:
# - curl / ca-certificates: fetch rustup over HTTPS
# - build-essential: C compiler and linker used by the Rust toolchain
# - pkg-config + libsqlite3-dev: rusqlite is built without the bundled
#   SQLite feature, so it links against the system SQLite via pkg-config
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        curl \
        ca-certificates \
        build-essential \
        pkg-config \
        libsqlite3-dev \
    && rm -rf /var/lib/apt/lists/*

# Install a minimal stable Rust toolchain with rustup.
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
    | sh -s -- -y --profile minimal --default-toolchain stable
ENV PATH="/root/.cargo/bin:${PATH}"

WORKDIR /src

# Copy the whole repository (Cargo.toml, Cargo.lock, .cargo, src, ...).
# Tip: keep the build context small with a .dockerignore that excludes target/.
COPY . /src

# The repository's .cargo/config.toml pins a Windows absolute target-dir,
# which is meaningless on Linux. CARGO_TARGET_DIR takes precedence over the
# config file, so force the output into /src/target.
RUN CARGO_TARGET_DIR=/src/target cargo build --release

# ---------- Runtime stage ----------
FROM debian:bookworm-slim

# sqlite3 CLI used to load the extension and execute SQL.
RUN apt-get update \
    && apt-get install -y --no-install-recommends sqlite3 \
    && rm -rf /var/lib/apt/lists/*

# Install the loadable extension built above.
COPY --from=builder /src/target/release/libsqlite_everything.so /usr/local/lib/

# Load the extension into an in-memory database, then run the SQL passed as
# arguments. The entry point is given explicitly because the exported symbol
# is sqlite3_extension_init. Example:
#   docker run --rm sqlite-everything "select slugify('A B');"
ENTRYPOINT ["sqlite3", "-cmd", ".load /usr/local/lib/libsqlite_everything.so sqlite3_extension_init", ":memory:"]
CMD ["select slugify('A B');"]
