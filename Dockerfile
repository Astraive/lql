FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e

RUN groupadd --gid 10001 lql \
    && useradd --uid 10001 --gid lql --no-create-home --shell /usr/sbin/nologin lql

COPY dist/lql /usr/local/bin/lql
RUN chmod 0755 /usr/local/bin/lql

USER 10001:10001

ENTRYPOINT ["/usr/local/bin/lql"]
CMD ["--version"]
