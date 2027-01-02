{{- define "acme.labels" -}}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{ include "acme.selectorLabels" . }}
{{- with .Values.global.labels }}
{{ toYaml . }}
{{- end }}
{{- end }}

{{- define "acme.selectorLabels" -}}
app.kubernetes.io/name: {{ .Chart.Name }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}

{{/* metadata.labels of an object: ctx = root, component = name. */}}
{{- define "acme.componentLabels" -}}
{{ include "acme.labels" .ctx }}
app.kubernetes.io/component: {{ .component }}
{{- end }}

{{/*
Labels of a pod template or a volume claim template: as componentLabels, without the chart's
version. A pod's labels change only when the pod must restart, and a claim template cannot change.
*/}}
{{- define "acme.stableLabels" -}}
{{ include "acme.selectorLabels" .ctx }}
app.kubernetes.io/component: {{ .component }}
{{- with .ctx.Values.global.labels }}
{{ toYaml . }}
{{- end }}
{{- end }}

{{- define "acme.name" -}}
{{ .ctx.Release.Name }}-{{ .component }}
{{- end }}

{{/*
An image reference from images.<name>: (dict "ctx" $ "name" "api"). global.imageRegistry replaces
the registry. A digest pins it; else the tag, which on Acme's own images defaults to appVersion.
*/}}
{{- define "acme.image" -}}
{{- $i := get .ctx.Values.images .name -}}
{{/* Only supported Postgres versions can open the data volume, even when pinned by digest. */}}
{{- if and (eq .name "postgres") (not (has $i.tag (list "pg16"))) -}}
{{- fail "unsupported Postgres tag, expected pg16" -}}
{{- end -}}
{{- $ref := $i.repository | required (printf "images.%s.repository must be set" .name) -}}
{{- with .ctx.Values.global.imageRegistry | default $i.registry -}}
{{- $ref = printf "%s/%s" . $ref -}}
{{- end -}}
{{- if $i.digest -}}
{{- printf "%s@%s" $ref $i.digest -}}
{{- else -}}
{{- $tag := $i.tag | toString -}}
{{- if has .name (list "api" "web" "worker" "indexer" "scheduler" "model") -}}
{{- $tag = $tag | default .ctx.Chart.AppVersion -}}
{{- end -}}
{{- printf "%s:%s" $ref ($tag | required (printf "images.%s.tag or images.%s.digest must be set" .name .name)) -}}
{{- end -}}
{{- end }}

{{/* The pod-level settings every pod shares: pull secrets and the security context. */}}
{{- define "acme.podSpec" -}}
{{- with .ctx.Values.imagePullSecrets }}
imagePullSecrets:
  {{- toYaml . | nindent 2 }}
{{- end }}
{{- if .component }}
serviceAccountName: {{ include "acme.name" . }}
{{- end }}
automountServiceAccountToken: {{ .token | default false }}
{{- with .ctx.Values.global.priorityClassName }}
priorityClassName: {{ . }}
{{- end }}
securityContext:
  {{- $base := dict "runAsNonRoot" true "seccompProfile" (dict "type" "RuntimeDefault") }}
  {{- if not .ctx.Values.openshift.enabled }}
  {{- $base = merge $base (.user | default dict) }}
  {{- end }}
  {{- toYaml (mergeOverwrite $base (deepCopy (.ctx.Values.global.podSecurityContext | default dict))) | nindent 2 }}
{{- end }}

{{/* Pod annotations: global.annotations, plus checksums of what the pod reads at start. */}}
{{- define "acme.podAnnotations" -}}
{{- $a := deepCopy (.ctx.Values.global.annotations | default dict) -}}
{{/* A chart version change rolls every workload, even with unchanged images. */}}
{{- $_ := set $a "acme.example/chart-version" .ctx.Chart.Version -}}
{{- with .ctx.Values.global.caBundle }}
{{- $_ := set $a "checksum/ca-bundle" (sha256sum .) -}}
{{- end }}
{{- range $k, $v := (.extra | default dict) }}
{{- $_ := set $a $k $v -}}
{{- end }}
{{- with $a }}
annotations:
  {{- toYaml . | nindent 2 }}
{{- end }}
{{- end }}

{{- define "acme.containerSecurityContext" -}}
allowPrivilegeEscalation: false
readOnlyRootFilesystem: {{ .readOnly | default false }}
capabilities:
  drop: ["ALL"]
{{- end }}

{{/* NO_PROXY: the chart's own services and the cluster, then global.noProxy. */}}
{{- define "acme.noProxy" -}}
{{- $r := .Release.Name -}}
{{- $own := list "localhost" "127.0.0.1" ".svc" ".cluster.local" -}}
{{- range list "api" "web" "identity" "model" "postgres" "rabbitmq" "valkey" -}}
{{- $own = append $own (printf "%s-%s" $r .) -}}
{{- end -}}
{{- with .Values.global.noProxy -}}
{{- $own = append $own . -}}
{{- end -}}
{{- join "," $own -}}
{{- end }}

{{/* Environment every container gets: the proxy and the CA bundle. */}}
{{- define "acme.globalEnv" -}}
{{- if .Values.global.proxy }}
- name: HTTP_PROXY
  value: {{ .Values.global.proxy | quote }}
- name: http_proxy
  value: {{ .Values.global.proxy | quote }}
- name: HTTPS_PROXY
  value: {{ .Values.global.proxy | quote }}
- name: https_proxy
  value: {{ .Values.global.proxy | quote }}
- name: NO_PROXY
  value: {{ include "acme.noProxy" . | quote }}
- name: no_proxy
  value: {{ include "acme.noProxy" . | quote }}
# Node's fetch reads the proxy variables only with this set.
- name: NODE_USE_ENV_PROXY
  value: "1"
{{- end }}
{{- if .Values.global.caBundle }}
- name: NODE_EXTRA_CA_CERTS
  value: /etc/acme/ca/ca.crt
# Go (Dex) reads every file in these directories, the system's and the bundle's.
- name: SSL_CERT_DIR
  value: /etc/ssl/certs:/etc/acme/ca
{{- end }}
{{- end }}

{{- define "acme.caVolumeMount" -}}
{{- if .Values.global.caBundle }}
- name: ca-bundle
  mountPath: /etc/acme/ca
  readOnly: true
{{- end }}
{{- end }}

{{- define "acme.caVolume" -}}
{{- if .Values.global.caBundle }}
- name: ca-bundle
  configMap:
    name: {{ .Release.Name }}-ca-bundle
{{- end }}
{{- end }}

{{/* Secret names: the vendor's own (existingSecret) or the generated one. */}}
{{- define "acme.secretName" -}}
{{- $v := get .ctx.Values .component -}}
{{- $v.existingSecret | default (printf "%s-%s" .ctx.Release.Name .component) -}}
{{- end }}

{{/*
A generated password Secret, kept on uninstall and read back on upgrade. ctx, component, keys:
a dict of key -> length of a random value.
*/}}
{{- define "acme.generatedSecret" -}}
{{- $name := printf "%s-%s" .ctx.Release.Name .component -}}
{{- $existing := lookup "v1" "Secret" .ctx.Release.Namespace $name -}}
apiVersion: v1
kind: Secret
metadata:
  name: {{ $name }}
  labels:
    {{- include "acme.componentLabels" . | nindent 4 }}
  annotations:
    # Uninstall keeps it: the data it opens is kept too.
    helm.sh/resource-policy: keep
type: Opaque
data:
  {{- range $key, $length := .keys }}
  {{- if and $existing (hasKey $existing.data $key) }}
  {{ $key }}: {{ index $existing.data $key }}
  {{- else }}
  {{ $key }}: {{ randAlphaNum $length | b64enc }}
  {{- end }}
  {{- end }}
{{- end }}

{{/* Connection settings: in the chart or external. */}}
{{- define "acme.postgresEnv" -}}
{{- $e := .Values.postgres.external -}}
- name: PGHOST
  value: {{ $e.host | default (printf "%s-postgres" .Release.Name) | quote }}
- name: PGPORT
  value: {{ $e.port | quote }}
- name: PGDATABASE
  value: {{ $e.database | quote }}
- name: PGUSER
  value: {{ $e.user | quote }}
{{- with $e.sslmode }}
- name: PGSSLMODE
  value: {{ . | quote }}
{{- end }}
# Not in a URL: a password with URL characters (@ / # %) would break it.
- name: PGPASSWORD
  valueFrom:
    secretKeyRef:
      name: {{ include "acme.secretName" (dict "ctx" . "component" "postgres") }}
      key: password
{{- end }}

{{- define "acme.rabbitmqEnv" -}}
{{- $e := .Values.rabbitmq.external -}}
- name: RABBITMQ_HOST
  value: {{ $e.host | default (printf "%s-rabbitmq" .Release.Name) | quote }}
- name: RABBITMQ_PORT
  value: {{ $e.port | quote }}
- name: RABBITMQ_USER
  value: {{ $e.user | quote }}
- name: RABBITMQ_VHOST
  value: {{ $e.vhost | quote }}
- name: RABBITMQ_PREFIX
  value: {{ printf "%s-%s" .Release.Namespace .Release.Name | quote }}
- name: RABBITMQ_PASSWORD
  valueFrom:
    secretKeyRef:
      name: {{ include "acme.secretName" (dict "ctx" . "component" "rabbitmq") }}
      key: password
{{- end }}

{{- define "acme.valkeyEnv" -}}
{{- $e := .Values.valkey.external -}}
- name: VALKEY_HOST
  value: {{ $e.host | default (printf "%s-valkey" .Release.Name) | quote }}
- name: VALKEY_PORT
  value: {{ $e.port | quote }}
- name: VALKEY_PASSWORD
  valueFrom:
    secretKeyRef:
      name: {{ include "acme.secretName" (dict "ctx" . "component" "valkey") }}
      key: password
- name: VALKEY_KEY_PREFIX
  value: {{ printf "%s/%s:" .Release.Namespace .Release.Name | quote }}
{{- end }}

{{/* The in-chart model runs when enabled and no model.url is set: model.url wins. */}}
{{- define "acme.localModel" -}}
{{- if and .Values.localModel.enabled (not .Values.model.url) }}true{{ end }}
{{- end }}

{{- define "acme.modelEnv" -}}
{{- if include "acme.localModel" . }}
- name: MODEL_URL
  value: http://{{ .Release.Name }}-model:8080/v1
- name: MODEL_EMBEDDINGS_URL
  value: http://{{ .Release.Name }}-model:8081/v1
- name: MODEL_CHAT_MODEL
  value: qwen2.5-0.5b-instruct
- name: MODEL_EMBEDDING_MODEL
  value: bge-small-en-v1.5
{{- else }}
- name: MODEL_URL
  value: {{ .Values.model.url | required "model.url must be set, or localModel.enabled=true" | quote }}
- name: MODEL_EMBEDDINGS_URL
  value: {{ .Values.model.embeddingsUrl | quote }}
- name: MODEL_CHAT_MODEL
  value: {{ .Values.model.chatModel | quote }}
- name: MODEL_EMBEDDING_MODEL
  value: {{ .Values.model.embeddingModel | quote }}
{{- with .Values.model.existingSecret }}
- name: MODEL_API_KEY
  valueFrom:
    secretKeyRef:
      name: {{ . }}
      key: apiKey
{{- end }}
{{- end }}
{{- end }}

{{/*
One of Acme's five services as a Deployment: ctx, component, replicas, env (rendered YAML list).
*/}}
{{- define "acme.service" -}}
{{- $ctx := .ctx -}}
apiVersion: apps/v1
kind: Deployment
metadata:
  {{/* The indexer and its database share a name across kinds, with distinct selectors. */}}
  name: {{ if eq .component "indexer" }}{{ $ctx.Release.Name }}-postgres{{ else }}{{ include "acme.name" . }}{{ end }}
  labels:
    {{- include "acme.componentLabels" . | nindent 4 }}
spec:
  replicas: {{ .replicas }}
  # One new pod at a time, and an old one goes only once the new one is ready.
  strategy:
    type: RollingUpdate
    rollingUpdate:
      maxSurge: 1
      maxUnavailable: 0
  selector:
    matchLabels:
      {{- include "acme.selectorLabels" $ctx | nindent 6 }}
      app.kubernetes.io/component: {{ .component }}
  template:
    metadata:
      labels:
        {{- include "acme.stableLabels" . | nindent 8 }}
      {{- include "acme.podAnnotations" (dict "ctx" $ctx) | nindent 6 }}
    spec:
      {{- include "acme.podSpec" . | nindent 6 }}
      initContainers:
        - name: wait-bootstrap
          image: {{ include "acme.image" (dict "ctx" $ctx "name" .component) }}
          # The previous revision can still have a key in the same Secret.
          # Kubelet can take a minute to refresh an optional Secret volume. Allow three minutes.
          command:
            - sh
            - -ec
            - |
              if ! timeout 180 sh -c 'until test -s /bootstrap/key && grep -qx "{{ $ctx.Release.Revision }}" /bootstrap/revision 2>/dev/null; do sleep 2; done'; then
                echo "Secret {{ $ctx.Release.Name }}-bootstrap has no readable, nonempty key for revision {{ $ctx.Release.Revision }}" >&2
                exit 1
              fi
          volumeMounts:
            - name: bootstrap
              mountPath: /bootstrap
              readOnly: true
          securityContext:
            {{- include "acme.containerSecurityContext" (dict "readOnly" true) | nindent 12 }}
          resources:
            {{- toYaml $ctx.Values.resources | nindent 12 }}
      {{- if ne .component "web" }}
        - name: wait-postgres
          image: {{ include "acme.image" (dict "ctx" $ctx "name" .component) }}
          command: ["node", "wait-postgres.ts"]
          securityContext:
            {{- include "acme.containerSecurityContext" (dict "readOnly" true) | nindent 12 }}
          resources:
            {{- toYaml $ctx.Values.resources | nindent 12 }}
          env:
            {{- include "acme.postgresEnv" $ctx | nindent 12 }}
            {{- include "acme.globalEnv" $ctx | nindent 12 }}
          {{- with include "acme.caVolumeMount" $ctx }}
          volumeMounts:
            {{- . | nindent 12 }}
          {{- end }}
      {{- end }}
      containers:
        - name: {{ .component }}
          image: {{ include "acme.image" (dict "ctx" $ctx "name" .component) }}
          securityContext:
            {{- include "acme.containerSecurityContext" (dict "readOnly" true) | nindent 12 }}
          ports:
            - name: http
              containerPort: 8080
          env:
            - name: PORT
              value: "8080"
            - name: LOG_LEVEL
              value: {{ $ctx.Values.logLevel | quote }}
            {{- include "acme.globalEnv" $ctx | nindent 12 }}
            {{- .env | nindent 12 }}
          readinessProbe:
            httpGet:
              path: /healthz
              port: http
            periodSeconds: 5
          resources:
            {{- toYaml $ctx.Values.resources | nindent 12 }}
          {{- with include "acme.caVolumeMount" $ctx }}
          volumeMounts:
            {{- . | nindent 12 }}
          {{- end }}
      volumes:
        - name: bootstrap
          secret:
            secretName: {{ $ctx.Release.Name }}-bootstrap
            optional: true
        {{- include "acme.caVolume" $ctx | nindent 8 }}
{{- end }}
