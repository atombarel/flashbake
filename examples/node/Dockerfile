FROM node:24-alpine
WORKDIR /app
COPY index.js .
RUN node --check index.js && chown -R node:node /app
USER node
RUN node -p 'process.getuid()' > /app/uid
CMD ["node", "index.js"]
