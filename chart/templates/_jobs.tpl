{{- define "ferrisrbe.runnerEnv" -}}
{{- include "ferrisrbe.runnerEnvBase" . }}
{{- if .Values.auth.enabled }}
- name: FERRIS_CI_TOKEN
  valueFrom:
    secretKeyRef:
      name: {{ default (include "ferrisrbe.tokensSecret" .) .Values.runner.tokenSecret.name }}
      key: {{ .Values.runner.tokenSecret.key }}
{{- end }}
{{- end -}}

{{- define "ferrisrbe.runnerEnvBase" -}}
{{- $fullname := include "ferrisrbe.fullname" . -}}
- name: LANG
  value: C.UTF-8
- name: FERRIS_API_URL
  value: {{ printf "http://%s:8080" $fullname | quote }}
- name: FERRIS_ENDPOINT
  value: {{ printf "http://%s-data:9094" $fullname | quote }}
- name: FERRIS_TOKEN_ENV
  value: FERRIS_CI_TOKEN
{{- with .Values.runner.cacheDir }}
- name: FERRIS_CACHE
  value: {{ . | quote }}
{{- end }}
{{- end -}}

{{- define "ferrisrbe.jobLabels" -}}
app.kubernetes.io/name: {{ default .root.Chart.Name .root.Values.nameOverride }}
app.kubernetes.io/instance: {{ .root.Release.Name }}
app.kubernetes.io/part-of: ferrisrbe
app.kubernetes.io/component: {{ .component }}
{{- end -}}

{{- define "ferrisrbe.producerJob" -}}
{{- $labels := dict "root" . "component" "snapshot-producer" -}}
{{- with .Values.snapshots -}}
apiVersion: batch/v1
kind: Job
metadata:
  namespace: {{ $.Release.Namespace }}
  labels:
    {{- include "ferrisrbe.jobLabels" $labels | nindent 4 }}
spec:
  backoffLimit: 0
  ttlSecondsAfterFinished: 900
  activeDeadlineSeconds: 5400
  template:
    metadata:
      labels:
        {{- include "ferrisrbe.jobLabels" $labels | nindent 8 }}
    spec:
      restartPolicy: Never
      automountServiceAccountToken: false
      terminationGracePeriodSeconds: 60
      {{- with $.Values.runner.imagePullSecrets }}
      imagePullSecrets:
        {{- toYaml . | nindent 8 }}
      {{- end }}
      {{- with .nodeSelector }}
      nodeSelector:
        {{- toYaml . | nindent 8 }}
      {{- end }}
      {{- with .tolerations }}
      tolerations:
        {{- toYaml . | nindent 8 }}
      {{- end }}
      affinity:
        podAntiAffinity:
          requiredDuringSchedulingIgnoredDuringExecution:
            - labelSelector:
                matchLabels:
                  app.kubernetes.io/instance: {{ $.Release.Name }}
                  app.kubernetes.io/component: snapshot-producer
              topologyKey: kubernetes.io/hostname
      containers:
        - name: producer
          image: "{{ $.Values.runner.image.repository }}:{{ $.Values.runner.image.tag }}"
          imagePullPolicy: {{ $.Values.runner.image.pullPolicy }}
          command: [{{ $.Values.runner.binary | quote }}, produce, --once]
          env:
            {{- include "ferrisrbe.runnerEnv" $ | nindent 12 }}
            - name: POD_NAME
              valueFrom:
                fieldRef:
                  fieldPath: metadata.name
            - name: FERRIS_DIR
              value: /var/lib/ferris
            - name: FERRIS_SCRATCH
              value: /scratch
            - name: FERRIS_METRICS_DIR
              value: /var/lib/ferris-metrics
            - name: FERRIS_BES_BACKEND
              value: {{ printf "grpc://%s:9094" (include "ferrisrbe.fullname" $) | quote }}
            - name: FERRIS_ORIGINS
              value: {{ required "snapshots.origins names the repositories to warm, as their builds' REPO_URL" (join " " .origins) | quote }}
            - name: FERRIS_POOL_SIZE
              value: {{ .poolSize | quote }}
            {{- with .cloneSuffix }}
            - name: FERRIS_CLONE_SUFFIX
              value: {{ . | quote }}
            {{- end }}
            {{- with .gitSecret }}
            - name: FERRIS_GIT_USER
              valueFrom:
                secretKeyRef:
                  name: {{ . }}
                  key: user
            - name: FERRIS_GIT_TOKEN
              valueFrom:
                secretKeyRef:
                  name: {{ . }}
                  key: token
            {{- end }}
            {{- include "ferrisrbe.env" .env | nindent 12 }}
          {{- with .resources }}
          resources:
            {{- toYaml . | nindent 12 }}
          {{- end }}
          securityContext:
            privileged: true
            runAsUser: 0
          volumeMounts:
            - name: work
              mountPath: /var/lib/ferris
            - name: metrics
              mountPath: /var/lib/ferris-metrics
            - name: dev
              mountPath: /dev
            - name: scratch
              mountPath: /scratch
      volumes:
        - name: work
          emptyDir: {}
        - name: metrics
          emptyDir: {}
        - name: dev
          hostPath:
            path: /dev
        - name: scratch
          emptyDir:
            medium: Memory
            sizeLimit: {{ .scratchSizeLimit }}
{{- end }}
{{- end -}}

{{- define "ferrisrbe.prefetchJob" -}}
{{- $labels := dict "root" . "component" "snapshot-prefetch" -}}
{{- with .Values.prefetch -}}
apiVersion: batch/v1
kind: Job
metadata:
  namespace: {{ $.Release.Namespace }}
  labels:
    {{- include "ferrisrbe.jobLabels" $labels | nindent 4 }}
spec:
  backoffLimit: 0
  ttlSecondsAfterFinished: 600
  activeDeadlineSeconds: 2400
  template:
    metadata:
      labels:
        {{- include "ferrisrbe.jobLabels" $labels | nindent 8 }}
    spec:
      restartPolicy: Never
      automountServiceAccountToken: false
      terminationGracePeriodSeconds: 60
      {{- with $.Values.runner.imagePullSecrets }}
      imagePullSecrets:
        {{- toYaml . | nindent 8 }}
      {{- end }}
      {{- if or .taint .tolerations }}
      tolerations:
        {{- with .taint }}
        - key: {{ . }}
          operator: Exists
          effect: NoSchedule
        {{- end }}
        {{- with .tolerations }}
        {{- toYaml . | nindent 8 }}
        {{- end }}
      {{- end }}
      containers:
        - name: prefetch
          image: "{{ $.Values.runner.image.repository }}:{{ $.Values.runner.image.tag }}"
          imagePullPolicy: {{ $.Values.runner.image.pullPolicy }}
          command: [{{ $.Values.runner.binary | quote }}, prefetch]
          env:
            {{- include "ferrisrbe.runnerEnv" $ | nindent 12 }}
            - name: FERRIS_CENTRAL_DIR
              value: {{ .centralDir | quote }}
            - name: FERRIS_SCRATCH
              value: /scratch
            {{- include "ferrisrbe.env" .env | nindent 12 }}
          {{- with .resources }}
          resources:
            {{- toYaml . | nindent 12 }}
          {{- end }}
          securityContext:
            privileged: true
            runAsUser: 0
          volumeMounts:
            - name: central
              mountPath: {{ .centralDir }}
            - name: dev
              mountPath: /dev
            - name: scratch
              mountPath: /scratch
      volumes:
        - name: central
          hostPath:
            path: {{ .centralDir }}
            type: DirectoryOrCreate
        - name: dev
          hostPath:
            path: /dev
        - name: scratch
          emptyDir: {}
{{- end }}
{{- end -}}

{{- define "ferrisrbe.sandboxPod" -}}
{{- $fullname := include "ferrisrbe.fullname" . -}}
{{- with .Values.sandboxes -}}
apiVersion: v1
kind: Pod
metadata:
  namespace: {{ $.Release.Namespace }}
  labels:
    app.kubernetes.io/name: {{ default $.Chart.Name $.Values.nameOverride }}
    app.kubernetes.io/instance: {{ $.Release.Name }}
    app.kubernetes.io/part-of: ferrisrbe
  annotations:
    ferrisrbe.dev/agent-only: '{"volumes": [], "env": []}'
spec:
  automountServiceAccountToken: false
  enableServiceLinks: false
  terminationGracePeriodSeconds: 10
  {{- with $.Values.runner.imagePullSecrets }}
  imagePullSecrets:
    {{- toYaml . | nindent 4 }}
  {{- end }}
  {{- with .nodeSelector }}
  nodeSelector:
    {{- toYaml . | nindent 4 }}
  {{- end }}
  {{- with .tolerations }}
  tolerations:
    {{- toYaml . | nindent 4 }}
  {{- end }}
  containers:
    - name: sandbox
      image: "{{ $.Values.runner.image.repository }}:{{ $.Values.runner.image.tag }}"
      imagePullPolicy: {{ $.Values.runner.image.pullPolicy }}
      command:
        {{- if .command }}
        {{- toYaml .command | nindent 8 }}
        {{- else }}
        - /bin/bash
        - /opt/ferris-sandbox/sandbox.sh
        {{- end }}
      securityContext:
        privileged: true
        runAsUser: 0
        runAsGroup: 0
      {{- with .readinessProbe }}
      readinessProbe:
        {{- toYaml . | nindent 8 }}
      {{- end }}
      env:
        {{- include "ferrisrbe.runnerEnvBase" $ | nindent 8 }}
        {{- if $.Values.auth.enabled }}
        - name: FERRIS_CI_TOKEN
          valueFrom:
            secretKeyRef:
              name: {{ default (include "ferrisrbe.tokensSecret" $) .tokenSecret.name }}
              key: {{ .tokenSecret.key }}
        {{- end }}
        - name: FERRIS_RUNNER
          value: {{ $.Values.runner.binary | quote }}
        - name: FERRIS_JOB_USER
          value: {{ .jobUser | quote }}
        - name: HOME
          value: {{ .jobHome | quote }}
        - name: USER
          value: {{ .jobUser | quote }}
        - name: LOGNAME
          value: {{ .jobUser | quote }}
        - name: FERRIS_CENTRAL_DIR
          value: {{ $.Values.prefetch.centralDir | quote }}
        - name: FERRIS_SCRATCH
          value: /scratch
        {{- with .gitSecret }}
        - name: FERRIS_GIT_USER
          valueFrom:
            secretKeyRef:
              name: {{ . }}
              key: user
        - name: FERRIS_GIT_TOKEN
          valueFrom:
            secretKeyRef:
              name: {{ . }}
              key: token
        {{- end }}
        {{- include "ferrisrbe.env" .env | nindent 8 }}
      {{- with .resources }}
      resources:
        {{- toYaml . | nindent 8 }}
      {{- end }}
      volumeMounts:
        - name: scripts
          mountPath: /opt/ferris-sandbox
          readOnly: true
        - name: central
          mountPath: {{ $.Values.prefetch.centralDir }}
        - name: metrics
          mountPath: /var/lib/ferris-metrics
        - name: scratch
          mountPath: /scratch
  volumes:
    - name: scripts
      configMap:
        name: {{ $fullname }}-sandbox
        defaultMode: 493
    - name: central
      hostPath:
        path: {{ $.Values.prefetch.centralDir }}
        type: DirectoryOrCreate
    - name: metrics
      emptyDir: {}
    - name: scratch
      emptyDir: {}
{{- end }}
{{- end -}}
