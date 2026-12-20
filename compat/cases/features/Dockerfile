FROM alpine:3.22 AS build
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
