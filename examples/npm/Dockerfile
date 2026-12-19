FROM node:24-alpine AS deps
ENV NPM_CONFIG_UPDATE_NOTIFIER=false CI=true
WORKDIR /app
COPY package*.json ./
COPY vendor/ ./vendor/
RUN --mount=type=cache,target=/root/.npm npm ci --offline --no-audit --no-fund
FROM deps AS build
COPY . .
RUN test ! -f omitted.txt && npm run build
FROM node:24-alpine
WORKDIR /srv
COPY --from=build --chown=node:node /app/dist/ ./
USER node
CMD ["node","index.js"]
