ARG ALPINE=alpine:3.22
FROM ${ALPINE} AS build
ARG GREETING=bonjour
WORKDIR /work
COPY src/ ./
RUN test ! -f secret.env && mkdir -p /out && \
    printf '%s %s\n' "$GREETING" "$(cat name.txt)" > /out/message
RUN rm name.txt && test -s /out/message
FROM ${ALPINE}
WORKDIR /app
COPY --from=build --chown=1000:1000 --chmod=0444 /out/message ./message
ENV MODE=production
LABEL example="Flashbake multi-stage"
USER 1000:1000
EXPOSE 8080
HEALTHCHECK --interval=10s --retries=2 CMD test -s /app/message
ENTRYPOINT ["/bin/cat"]
CMD ["message"]
