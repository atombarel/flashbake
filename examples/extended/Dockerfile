FROM alpine:3.22
RUN --mount=type=cache,target=/var/cache/flashbake \
    echo cached > /var/cache/flashbake/message && cp /var/cache/flashbake/message /message
CMD ["cat", "/message"]
