# SPDX-License-Identifier: AGPL-3.0-only
# AWS: the router's secrets: four, and the WorkOS API key when it is on. The operator fills the Secrets Manager
# entries by hand (deploy-aws.md), so no value ever sits in the OpenTofu state. The
# router's execution role reads them and ECS hands them to the router as environment
# variables, under the names the config loader reads.

locals {
  router_secrets = merge({
    KNOGGIN_AUTH__WEB_CLIENT_SECRET = var.auth_web_client_secret_arn
    KNOGGIN_INTERNAL__SECRET        = var.internal_secret_arn
    KNOGGIN_INTERNAL__CERT          = var.internal_cert_arn
    KNOGGIN_INTERNAL__KEY           = var.internal_key_arn
    },
    var.workos_api_key_secret_arn == null ? {} : { KNOGGIN_AUTH__WORKOS_API_KEY = var.workos_api_key_secret_arn },
  )
}
