FROM oven/bun:1 AS build
WORKDIR /src
COPY *.ts .
RUN bun build index.ts --target=bun --outdir=/out
FROM oven/bun:1-alpine
COPY --from=build /out/ /app/
USER bun
CMD ["bun", "/app/index.js"]
