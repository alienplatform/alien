{{- define "acme.labels" -}}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{ include "acme.selectorLabels" . }}
{{- end }}

{{- define "acme.selectorLabels" -}}
app.kubernetes.io/name: {{ .Chart.Name }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}

{{- define "acme.postgresName" -}}
{{ .Release.Name }}-postgres
{{- end }}

{{- define "acme.postgresSecretName" -}}
{{ .Values.postgres.existingSecret | default (include "acme.postgresName" .) }}
{{- end }}

{{- define "acme.containerSecurityContext" -}}
allowPrivilegeEscalation: false
capabilities:
  drop: ["ALL"]
{{- end }}
