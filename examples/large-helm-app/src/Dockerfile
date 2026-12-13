# One target per service: docker build --target <api|web|worker|indexer|scheduler> .
# Every target runs as uid 1000 with a read-only root filesystem; Node writes nothing to disk.
# Plain JavaScript packages are identical across platforms. Install native packages on the target platform.
FROM --platform=$BUILDPLATFORM node:22-alpine@sha256:2dcba0c1231f6aeb65339ab6c76a46f4c1e5f697de5a48243abdcbf50edbc498 AS deps
WORKDIR /app
COPY package.json package-lock.json ./
RUN npm ci --omit=dev

FROM node:22-alpine@sha256:2dcba0c1231f6aeb65339ab6c76a46f4c1e5f697de5a48243abdcbf50edbc498 AS base
WORKDIR /app
ENV NODE_ENV=production
COPY package.json package-lock.json ./
COPY --from=deps /app/node_modules ./node_modules
COPY lib ./lib
COPY wait-postgres.ts ./
# Numeric, so Kubernetes can check runAsNonRoot without a runAsUser in the chart.
USER 1000:1000
EXPOSE 8080

FROM base AS api
COPY api.ts bootstrap.ts ./
CMD ["node", "api.ts"]

FROM base AS web
COPY web.ts ./
CMD ["node", "web.ts"]

FROM base AS worker
COPY worker.ts ./
CMD ["node", "worker.ts"]

FROM base AS indexer
COPY indexer.ts ./
CMD ["node", "indexer.ts"]

FROM base AS scheduler
COPY scheduler.ts ./
CMD ["node", "scheduler.ts"]
