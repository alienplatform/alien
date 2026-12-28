terraform {
  required_version = ">= 1.11"

  required_providers {
    helm = {
      source  = "hashicorp/helm"
      version = "~> 3.3.0"
    }
    kubernetes = {
      source  = "hashicorp/kubernetes"
      version = "~> 3.6.0"
    }
  }
}

provider "kubernetes" {
  config_path = var.kubeconfig
}

locals {
  host = split("/", var.registry)[0]
  # The operator is named from alien.yaml's name. var.chart is Chart.yaml's name: the same only while the two agree.
  product = "acme"
  # The operator's namespace as the chart names it: past 63 characters it is cut and ends with a
  # short hash of the full name.
  operator_namespace = (
    length("${var.namespace}-${local.product}-operator") > 63
    ? "${substr("${var.namespace}-${local.product}-operator", 0, 56)}-${substr(sha256("${var.namespace}-${local.product}-operator"), 0, 6)}"
    : "${var.namespace}-${local.product}-operator"
  )
  pull = try(jsondecode(data.kubernetes_secret_v1.pull.data[".dockerconfigjson"]).auths[local.host], null)
}

# The operator keeps the chart's pull token here and renews it.
data "kubernetes_secret_v1" "pull" {
  metadata {
    name      = "${local.product}-pull"
    namespace = local.operator_namespace
  }
}

provider "helm" {
  kubernetes = { config_path = var.kubeconfig }

  # The first install creates the pull Secret. The enrollment code reads the chart until then.
  registries = [{
    url      = "oci://${local.host}"
    username = local.pull == null ? "setup" : local.pull.username
    password = local.pull == null ? var.enrollment_code : local.pull.password
  }]
}

resource "helm_release" "acme" {
  name             = var.chart
  namespace        = var.namespace
  create_namespace = true
  repository       = "oci://${var.registry}/charts"
  chart            = var.chart

  set = concat(
    [{ name = "api.logLevel", value = var.log_level }],
    var.ca_bundle == null ? [] : [{ name = "global.caBundle", value = file(var.ca_bundle) }],
  )
  # Write-only: sent only when the revision changes, so only the first apply sends the code.
  set_wo = [
    { name = "${local.product}-operator.enrollment.code", value = var.enrollment_code == null ? "" : var.enrollment_code },
  ]
  set_wo_revision = 1

  values = [yamlencode({ "${local.product}-operator" = { customerSettings = var.customer_settings, identityProof = { enabled = var.identity_proof } } })]

  lifecycle {
    ignore_changes = [version]
  }
}
