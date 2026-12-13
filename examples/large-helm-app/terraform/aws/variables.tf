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

variable "region" {
  type = string
}

variable "name" {
  description = "Unique name for this installation."
  type        = string
  validation {
    condition     = can(regex("^[a-z][a-z0-9]{2,19}$", var.name))
    error_message = "Use 3 to 20 lowercase letters and digits, starting with a letter."
  }
}

variable "vpc_id" {
  type    = string
  default = null
}

variable "private_subnet_ids" {
  type    = list(string)
  default = []
  validation {
    condition     = var.vpc_id == null ? length(var.private_subnet_ids) == 0 : length(distinct(var.private_subnet_ids)) >= 2
    error_message = "Supply both a VPC and private subnets in at least two zones, or neither."
  }
}

variable "deletion_protection" {
  type    = bool
  default = true
}

variable "final_snapshot" {
  type    = bool
  default = true
}

variable "iam_role_path" {
  type    = string
  default = "/"
}

variable "iam_permissions_boundary" {
  type    = string
  default = null
}

variable "iam_name_prefix" {
  type     = string
  default  = ""
  nullable = false
  validation {
    condition     = can(regex("^[A-Za-z0-9+=,.@_-]{0,9}$", var.iam_name_prefix))
    error_message = "Use up to nine IAM name characters so the generated cluster role fits even with a 20-character installation name."
  }
}

variable "tags" {
  type     = map(string)
  default  = {}
  nullable = false
}
