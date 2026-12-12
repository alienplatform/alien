# Helm downloads the chart at plan time. Neither its version nor its login can be unknown.
data "aws_eks_clusters" "region" {}

locals {
  cluster_exists = contains(data.aws_eks_clusters.region.names, var.name)
}

data "kubernetes_secret_v1" "pull" {
  count = local.cluster_exists ? 1 : 0
  metadata {
    name      = "${var.chart}-pull"
    namespace = var.namespace
  }
}

data "kubernetes_service_v1" "api" {
  count = local.cluster_exists ? 1 : 0
  metadata {
    name      = "${var.chart}-api"
    namespace = var.namespace
  }
}

locals {
  api  = one(data.kubernetes_service_v1.api[*].metadata[0])
  host = split("/", var.registry)[0]
  pull = try(jsondecode(data.kubernetes_secret_v1.pull[0].data[".dockerconfigjson"]).auths[local.host], null)
}

provider "helm" {
  kubernetes = {
    host                   = local.endpoint
    cluster_ca_certificate = local.ca
    exec                   = local.auth
  }
  registries = [{
    url      = "oci://${local.host}"
    username = local.pull == null ? "setup" : local.pull.username
    password = local.pull == null ? var.setup_code : local.pull.password
  }]
}

# The StatefulSet reuses a claim with this name and leaves it behind on uninstall.
resource "kubernetes_persistent_volume_claim_v1" "rabbitmq" {
  metadata {
    name      = "data-${var.chart}-rabbitmq-0"
    namespace = kubernetes_namespace_v1.app.metadata[0].name
  }
  spec {
    access_modes       = ["ReadWriteOnce"]
    storage_class_name = kubernetes_storage_class_v1.gp3.metadata[0].name
    resources {
      requests = { storage = "1Gi" }
    }
  }
  wait_until_bound = false
  depends_on       = [terraform_data.volumes]
}

locals {
  postgres = {
    external = {
      host     = local.db_host
      database = "acme"
      user     = "acme"
      sslmode  = "verify-full"
    }
    existingSecret = kubernetes_secret_v1.app.metadata[0].name
  }
}

resource "helm_release" "acme" {
  name       = var.chart
  namespace  = kubernetes_namespace_v1.app.metadata[0].name
  repository = "oci://${var.registry}/charts"
  chart      = var.chart

  # The Service has no UID before install. State can lag an operator upgrade.
  version = try(local.api.uid, "") == "" ? null : trimprefix(local.api.labels["helm.sh/chart"], "${var.chart}-")

  values = [yamlencode({
    global   = { caBundle = local.db_ca }
    postgres = local.postgres
  })]
  set_sensitive = [
    { name = "${var.chart}-operator.enrollment.code", value = var.setup_code }
  ]
  depends_on = [kubernetes_job_v1.bootstrap, kubernetes_persistent_volume_claim_v1.rabbitmq]
}
