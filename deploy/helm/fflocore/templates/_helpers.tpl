{{/* 名称（可经 nameOverride 覆盖；钳制 63 字符）。 */}}
{{- define "fflocore.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{/* 全名：release-name + chart-name（可经 fullnameOverride 覆盖）。 */}}
{{- define "fflocore.fullname" -}}
{{- if .Values.fullnameOverride -}}
{{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- $name := default .Chart.Name .Values.nameOverride -}}
{{- if contains $name .Release.Name -}}
{{- .Release.Name | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- printf "%s-%s" .Release.Name $name | trunc 63 | trimSuffix "-" -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{- define "fflocore.chart" -}}
{{- printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{/* 公共标签。 */}}
{{- define "fflocore.labels" -}}
helm.sh/chart: {{ include "fflocore.chart" . }}
{{ include "fflocore.selectorLabels" . }}
{{- if .Chart.AppVersion }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
{{- end }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end -}}

{{/* selector 标签（不可变，勿加易变字段）。 */}}
{{- define "fflocore.selectorLabels" -}}
app.kubernetes.io/name: {{ include "fflocore.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end -}}

{{- define "fflocore.serviceAccountName" -}}
{{- if .Values.serviceAccount.create -}}
{{- default (include "fflocore.fullname" .) .Values.serviceAccount.name -}}
{{- else -}}
{{- default "default" .Values.serviceAccount.name -}}
{{- end -}}
{{- end -}}

{{/* 镜像 tag：image.tag 优先，否则取 Chart.appVersion。 */}}
{{- define "fflocore.imageTag" -}}
{{- default .Chart.AppVersion .Values.image.tag -}}
{{- end -}}

{{/* envFrom 引用的 Secret 名：existingSecret 优先，否则本 chart 渲染的 Secret（= fullname）。 */}}
{{- define "fflocore.secretName" -}}
{{- if .Values.secret.existingSecret -}}
{{- .Values.secret.existingSecret -}}
{{- else -}}
{{- include "fflocore.fullname" . -}}
{{- end -}}
{{- end -}}
