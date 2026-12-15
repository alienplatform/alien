variable "kubeconfig" {
  description = "Path to the kubeconfig whose current context selects the target cluster."
  type        = string
}

variable "registry" {
  description = "Registry host and workspace path between oci:// and /charts/ in the setup command."
  type        = string
}

variable "chart" {
  description = "Project name at the end of the chart address."
  type        = string
}

variable "namespace" {
  description = "Release namespace from the setup command."
  type        = string
}

variable "setup_code" {
  description = "Enrollment code from the setup command."
  type        = string
  sensitive   = true
}

variable "identity_proof" {
  description = "Enable operator identity proof when the setup command requests it."
  type        = bool
  default     = false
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
