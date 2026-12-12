terraform {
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

data "kubernetes_secret_v1" "pull" {
  metadata {
    name      = "${var.chart}-pull"
    namespace = var.namespace
  }
}

data "kubernetes_service_v1" "api" {
  metadata {
    name      = "${var.chart}-api"
    namespace = var.namespace
  }
}

locals {
  api  = data.kubernetes_service_v1.api.metadata[0]
  host = split("/", var.registry)[0]
  pull = try(jsondecode(data.kubernetes_secret_v1.pull.data[".dockerconfigjson"]).auths[local.host], null)
}

provider "helm" {
  kubernetes = { config_path = var.kubeconfig }

  # The first install creates the pull Secret. The operator renews it.
  registries = [{
    url      = "oci://${local.host}"
    username = local.pull == null ? "setup" : local.pull.username
    password = local.pull == null ? var.setup_code : local.pull.password
  }]
}

resource "helm_release" "acme" {
  name             = var.chart
  namespace        = var.namespace
  create_namespace = true
  repository       = "oci://${var.registry}/charts"
  chart            = var.chart

  # The Service has no UID before install. State can lag an operator upgrade.
  version = local.api.uid == "" ? null : trimprefix(local.api.labels["helm.sh/chart"], "${var.chart}-")

  set = concat(
    [{ name = "api.logLevel", value = var.log_level }],
    var.ca_bundle == null ? [] : [{ name = "global.caBundle", value = file(var.ca_bundle) }],
  )
  set_sensitive = [
    { name = "${var.chart}-operator.enrollment.code", value = var.setup_code },
  ]
}
