FROM oven/bun:1 AS bun
FROM node:24-bookworm AS build
COPY --from=bun /usr/local/bin/bun /usr/local/bin/
WORKDIR /web
COPY package.json bun.lock ./
RUN --mount=type=cache,target=/root/.bun/install/cache bun install --frozen-lockfile
COPY . .
RUN npm run build && test -s dist/index.html
FROM busybox:1.37.0-musl
COPY --from=build /web/dist /site
USER 1001:1001
EXPOSE 8080
CMD ["httpd","-f","-p","8080","-h","/site"]
