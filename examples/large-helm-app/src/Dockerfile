# Each service runs as uid 1000 with a read-only root filesystem; Node writes nothing to disk.
# Plain JavaScript packages are identical across platforms. Install native packages on the target platform.
FROM --platform=$BUILDPLATFORM node:22-alpine@sha256:2dcba0c1231f6aeb65339ab6c76a46f4c1e5f697de5a48243abdcbf50edbc498 AS deps
WORKDIR /app
COPY package.json package-lock.json ./
RUN npm ci --omit=dev

FROM node:22-alpine@sha256:2dcba0c1231f6aeb65339ab6c76a46f4c1e5f697de5a48243abdcbf50edbc498
WORKDIR /app
ENV NODE_ENV=production
COPY package.json package-lock.json ./
COPY --from=deps /app/node_modules ./node_modules
COPY lib ./lib
COPY api.ts web.ts worker.ts indexer.ts scheduler.ts wait-postgres.ts bootstrap.ts ./
# Numeric, so Kubernetes can check runAsNonRoot without a runAsUser in the chart.
USER 1000:1000
EXPOSE 8080

CMD ["node", "api.ts"]
