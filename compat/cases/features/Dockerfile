FROM alpine:3.22 AS build
RUN mkdir /owned && chown 100:101 /owned && chmod 1777 /owned
COPY increment /owned/value
RUN test "$(stat -c '%u:%g:%a' /owned)" = '100:101:1777' && touch /owned/another
ARG N=40
RUN --mount=type=bind,source=increment,target=/increment \
    --mount=type=cache,target=/cache \
    echo "$((N + $(cat /increment)))" >/cache/value \
# The shell must see one continuous command.
    && cp /cache/value /answer
FROM alpine:3.22
COPY --from=build --chmod=0400 --chown=1001:1001 /answer /answer
USER 1001:1001
CMD ["cat", "/answer"]
