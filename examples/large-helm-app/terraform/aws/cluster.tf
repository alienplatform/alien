locals {
  endpoint = module.eks.cluster_endpoint
  ca       = base64decode(module.eks.cluster_certificate_authority_data)
  auth = {
    api_version = "client.authentication.k8s.io/v1beta1"
    command     = "aws"
    args        = ["eks", "get-token", "--region", var.region, "--cluster-name", module.eks.cluster_name]
  }
}

provider "kubernetes" {
  host                   = local.endpoint
  cluster_ca_certificate = local.ca
  exec {
    api_version = local.auth.api_version
    command     = local.auth.command
    args        = local.auth.args
  }
}

resource "kubernetes_namespace_v1" "app" {
  metadata {
    name = var.namespace
  }
  depends_on = [module.eks]
}

resource "kubernetes_storage_class_v1" "gp3" {
  metadata {
    name        = "gp3"
    annotations = { "storageclass.kubernetes.io/is-default-class" = "true" }
  }
  storage_provisioner = "ebs.csi.aws.com"
  parameters = merge({
    type               = "gp3"
    encrypted          = "true"
    tagSpecification_1 = "Installation=${var.name}"
    }, {
    for index, key in keys(local.extra_tags) : "tagSpecification_${index + 2}" => "${key}=${local.extra_tags[key]}"
  })
  volume_binding_mode = "WaitForFirstConsumer"
  reclaim_policy      = "Delete"
  depends_on          = [module.eks]
}

# A claim disappears before the CSI driver finishes deleting its EBS volume.
resource "terraform_data" "volumes" {
  input = {
    region = var.region
    name   = var.name
  }
  depends_on = [kubernetes_storage_class_v1.gp3]

  provisioner "local-exec" {
    when = destroy
    environment = {
      AWS_REGION   = self.input.region
      INSTALLATION = self.input.name
    }
    command = <<-SH
      set -eu
      volumes=$(aws ec2 describe-volumes --filters \
        "Name=tag:Installation,Values=$INSTALLATION" \
        "Name=tag:ebs.csi.aws.com/cluster,Values=true" \
        --query 'Volumes[].VolumeId' --output text)
      for volume in $volumes; do
        aws ec2 wait volume-deleted --volume-ids "$volume"
      done
    SH
  }
}
