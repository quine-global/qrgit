### Compile Stage

FROM docker.io/rust:1.100 AS builder
WORKDIR /usr/src/qrgit
COPY . .
RUN apt-get update && apt-get install -y librocksdb9.1 librocksdb-dev llvm llvm-dev clang libclang-dev
RUN cargo install --path .

### Release Stage

FROM docker.io/debian:trixie
RUN apt-get update && apt-get install -y git && apt-get clean
COPY --from=builder /usr/local/cargo/bin/qrgit /usr/local/bin/qrgit
ENTRYPOINT ["/usr/local/bin/qrgit"]
