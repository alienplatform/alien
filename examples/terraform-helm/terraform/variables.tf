variable "kubeconfig" {
  description = "Path to the kubeconfig whose current context selects the target cluster."
  type        = string
}

variable "registry" {
  description = "Registry host and workspace path of the chart. The setup page's install.auto.tfvars.json sets it."
  type        = string
}

variable "chart" {
  description = "Project name at the end of the chart address."
  type        = string
}

variable "namespace" {
  description = "Release namespace. The setup page's install.auto.tfvars.json sets it."
  type        = string
}

variable "enrollment_code" {
  description = "Enrollment code from the setup page, needed only on the first apply."
  type        = string
  default     = null
  sensitive   = true
  ephemeral   = true
}

variable "log_level" {
  description = "Acme API log level."
  type        = string
  default     = "info"
}

variable "ca_bundle" {
  description = "Optional path to the PEM CA bundle for a private registry certificate."
  type        = string
  default     = null
}

variable "identity_proof" {
  description = "Whether the operator proves its cloud identity when it registers. The setup page's install.auto.tfvars.json sets it to true for a link made with --runtime eks, gke or aks."
  type        = bool
  default     = false
}

variable "customer_settings" {
  description = "The customer's settings by setting id. The setup page's install.auto.tfvars.json fills it when the release has settings the customer gives at install."
  type        = any
  default     = {}
}
