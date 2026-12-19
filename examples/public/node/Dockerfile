FROM node:24-slim
ENV NODE_ENV=production
WORKDIR /app
COPY package.json ./
COPY src/ ./src/
RUN node --check src/server.js && mkdir -p /app/data && chown node:node /app/data
USER node
EXPOSE 3000
CMD ["node", "src/server.js"]
