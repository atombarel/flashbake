FROM node:22-bookworm AS compiler
WORKDIR /src
COPY package*.json ./
RUN --mount=type=cache,target=/root/.npm npm ci --no-fund --no-audit --ignore-scripts
COPY . .
RUN npm run rollup && node --test test/unit/*.test.js
FROM node:22-alpine
WORKDIR /app
COPY --from=compiler /src/lib/marked.cjs .
USER node
CMD ["node","-e","console.log(require('./marked.cjs').parse('# Journal'))"]
