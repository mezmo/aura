{{/*
Expand the name of the chart.
*/}}
{{- define "aura.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" }}
{{- end }}

{{/*
Create a default fully qualified app name.
We truncate at 63 chars because some Kubernetes name fields are limited to this (by the DNS naming spec).
If release name contains chart name it will be used as a full name.
*/}}
{{- define "aura.fullname" -}}
{{- if .Values.fullnameOverride }}
{{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" }}
{{- else }}
{{- $name := default .Chart.Name .Values.nameOverride }}
{{- if contains $name .Release.Name }}
{{- .Release.Name | trunc 63 | trimSuffix "-" }}
{{- else }}
{{- printf "%s-%s" .Release.Name $name | trunc 63 | trimSuffix "-" }}
{{- end }}
{{- end }}
{{- end }}

{{/*
Create chart name and version as used by the chart label.
*/}}
{{- define "aura.chart" -}}
{{- printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{- end }}

{{/*
Common labels
*/}}
{{- define "aura.labels" -}}
helm.sh/chart: {{ include "aura.chart" . }}
{{ include "aura.selectorLabels" . }}
{{- if .Chart.AppVersion }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
{{- end }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end }}

{{/*
Selector labels
*/}}
{{- define "aura.selectorLabels" -}}
app.kubernetes.io/name: {{ include "aura.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}

{{/*
Create the name of the service account to use
*/}}
{{- define "aura.serviceAccountName" -}}
{{- if .Values.serviceAccount.create }}
{{- default (include "aura.fullname" .) .Values.serviceAccount.name }}
{{- else }}
{{- default "default" .Values.serviceAccount.name }}
{{- end }}
{{- end }}

{{/*
Create the name of the config configmap
*/}}
{{- define "aura.configMapName" -}}
{{- if .Values.config.existingConfigMap }}
{{- .Values.config.existingConfigMap }}
{{- else }}
{{- printf "%s-config" (include "aura.fullname" .) }}
{{- end }}
{{- end }}

{{/*
Create the name of the secrets
*/}}
{{- define "aura.secretName" -}}
{{- if .Values.secrets.existingSecret }}
{{- .Values.secrets.existingSecret }}
{{- else }}
{{- printf "%s-secrets" (include "aura.fullname" .) }}
{{- end }}
{{- end }}

{{/*
Determine if we should create a secret
*/}}
{{- define "aura.createSecret" -}}
{{- if and (not .Values.secrets.existingSecret) (or .Values.secrets.openaiApiKey .Values.secrets.anthropicApiKey .Values.secrets.mezmoApiKey .Values.secrets.awsAccessKeyId .Values.secrets.awsSecretAccessKey) }}
{{- true }}
{{- end }}
{{- end }}

{{/*
Container port that serves /metrics: metrics.port when set, else the API port
*/}}
{{- define "aura.metricsPort" -}}
{{- default .Values.server.httpPort .Values.metrics.port }}
{{- end }}

{{/*
Address the metrics listener binds (AURA_METRICS_LISTEN): server.host and
metrics.port. The server parses the value as a socket address, so the host
must be an IP literal in the form Rust's std::net parser takes: dotted IPv4
with each octet 0-255 and no leading zeros, or IPv6, bracketed here unless it
already is. Any other host fails the render rather than crash-loop the pod.
*/}}
{{- define "aura.metricsListen" -}}
{{- $host := toString .Values.server.host -}}
{{- $err := printf "metrics.port needs server.host to be an IPv4 or IPv6 literal (the metrics listener parses host:port as a socket address); got %q" $host -}}
{{- if hasPrefix "[" $host -}}
{{- $inner := trimSuffix "]" (trimPrefix "[" $host) -}}
{{- if and (hasSuffix "]" $host) (include "aura.isIPv6" $inner) -}}
{{ $host }}:{{ .Values.metrics.port }}
{{- else -}}
{{ fail $err }}
{{- end -}}
{{- else if contains ":" $host -}}
{{- if include "aura.isIPv6" $host -}}
[{{ $host }}]:{{ .Values.metrics.port }}
{{- else -}}
{{ fail $err }}
{{- end -}}
{{- else if include "aura.isIPv4" $host -}}
{{ $host }}:{{ .Values.metrics.port }}
{{- else -}}
{{ fail $err }}
{{- end -}}
{{- end }}

{{/*
"true" when the argument is a dotted IPv4 address Rust's Ipv4Addr parses:
four octets of 0-255, none with a leading zero
*/}}
{{- define "aura.isIPv4" -}}
{{- $octet := "(25[0-5]|2[0-4][0-9]|1[0-9][0-9]|[1-9]?[0-9])" -}}
{{- if regexMatch (printf "^%s(\\.%s){3}$" $octet $octet) . }}true{{ end -}}
{{- end }}

{{/*
"true" when the argument is an IPv6 address Rust's SocketAddrV6 parser takes
inside brackets: hex groups of 1-4 digits, at most one "::" standing for at
least one group, an optional dotted IPv4 tail counting as two groups, and an
optional numeric "%" scope id
*/}}
{{- define "aura.isIPv6" -}}
{{- $addr := toString . -}}
{{- $ok := true -}}
{{- if contains "%" $addr -}}
{{- $scoped := splitn "%" 2 $addr -}}
{{- $addr = $scoped._0 -}}
{{- if not (regexMatch "^[0-9]{1,10}$" $scoped._1) -}}{{- $ok = false -}}{{- end -}}
{{- end -}}
{{- $halves := splitList "::" $addr -}}
{{- $groups := 0 -}}
{{- if gt (len $halves) 2 -}}{{- $ok = false -}}{{- end -}}
{{- range $h, $half := $halves -}}
{{- if ne $half "" -}}
{{- $parts := splitList ":" $half -}}
{{- range $i, $part := $parts -}}
{{- $tail := and (eq $h (sub (len $halves) 1)) (eq $i (sub (len $parts) 1)) -}}
{{- if and $tail (contains "." $part) -}}
{{- if not (include "aura.isIPv4" $part) -}}{{- $ok = false -}}{{- end -}}
{{- $groups = add $groups 2 -}}
{{- else -}}
{{- if not (regexMatch "^[0-9A-Fa-f]{1,4}$" $part) -}}{{- $ok = false -}}{{- end -}}
{{- $groups = add $groups 1 -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- if eq (len $halves) 2 -}}
{{- if gt $groups 7 -}}{{- $ok = false -}}{{- end -}}
{{- else if ne $groups 8 -}}{{- $ok = false -}}
{{- end -}}
{{- if $ok }}true{{ end -}}
{{- end }}

{{/*
Name of the Service/container port that serves /metrics
*/}}
{{- define "aura.metricsPortName" -}}
{{- if .Values.metrics.port }}metrics{{ else }}http{{ end }}
{{- end }}

{{/*
=======================================================================
TOML Rendering Helpers
=======================================================================
Renders structured YAML values into valid TOML using Helm's built-in
toToml function (requires Helm 3.12+).
Used when config.content is empty and structured sections are provided.
*/}}

{{/*
aura.toml.section — Render a named TOML section via toToml.
Note: Helm's YAML parser turns ints into Go float64, so toToml may render
"8000.0" instead of "8000". Aura's config deserializer accepts both forms
(see lenient_int module), and plugin settings read a whole float as an
integer (PluginSettings), so no template-side fixup is needed.
*/}}
{{- define "aura.toml.section" -}}
{{- toToml (dict .name .val) -}}
{{- end }}

{{/*
aura.toml.renderConfig — Scaffold the config.toml from structured sections.
Each section is rendered independently via toToml. Only non-empty sections
are included. The layout here mirrors the TOML file structure.
*/}}
{{- define "aura.toml.renderConfig" -}}
{{- $cfg := .Values.config -}}
{{- range $section := list "llm" "agent" "vector_stores" "mcp" "tools" "orchestration" "orchestrator" "workers" "plugins" -}}
{{- $val := index $cfg $section | default dict -}}
{{- if not (empty $val) -}}
{{- include "aura.toml.section" (dict "name" $section "val" $val) }}
{{ end -}}
{{- end -}}
{{- with .Values.config.extra_toml }}
{{ . }}
{{- end -}}
{{- end }}
