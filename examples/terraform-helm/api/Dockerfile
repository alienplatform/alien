# Plain JavaScript packages are identical across platforms. Install native packages on the target platform.
FROM --platform=$BUILDPLATFORM node:22-alpine AS deps
WORKDIR /app
COPY package.json package-lock.json ./
RUN npm ci --omit=dev

FROM node:22-alpine
WORKDIR /app
ENV NODE_ENV=production
COPY package.json package-lock.json ./
COPY --from=deps /app/node_modules ./node_modules
COPY server.ts ./
USER node
EXPOSE 8080
CMD ["node", "server.ts"]
