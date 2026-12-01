# SPDX-License-Identifier: AGPL-3.0-only
# Checks the module without an account. Every run applies the module
# against a mock provider: nothing is sent to AWS and no credential is needed.

mock_provider "aws" {
  mock_data "aws_caller_identity" {
    defaults = { account_id = "111122223333" }
  }
  mock_data "aws_region" {
    defaults = { region = "eu-west-1", name = "eu-west-1" }
  }
  mock_data "aws_availability_zones" {
    defaults = { names = ["eu-west-1a", "eu-west-1b", "eu-west-1c"] }
  }
}

# The provider checks the form of ARNs it is handed, so the resources whose ARN another
# one takes get real-looking, distinct ones.
override_resource {
  target = aws_ecs_cluster.this
  values = { arn = "arn:aws:ecs:eu-west-1:111122223333:cluster/knoggin" }
}

override_resource {
  target = aws_iam_instance_profile.hosts
  values = { arn = "arn:aws:iam::111122223333:instance-profile/knoggin-hosts" }
}

override_resource {
  target = aws_iam_role.hosts
  values = { arn = "arn:aws:iam::111122223333:role/knoggin-hosts" }
}

override_resource {
  target = aws_iam_role.router
  values = { arn = "arn:aws:iam::111122223333:role/knoggin-router" }
}

override_resource {
  target = aws_iam_role.router_execution
  values = { arn = "arn:aws:iam::111122223333:role/knoggin-router-exec" }
}

override_resource {
  target = aws_iam_role.lifecycle
  values = { arn = "arn:aws:iam::111122223333:role/knoggin-lifecycle" }
}

override_resource {
  target = aws_iam_role.lifecycle_execution
  values = { arn = "arn:aws:iam::111122223333:role/knoggin-lifecycle-exec" }
}

override_resource {
  target = aws_iam_role.user_execution
  values = { arn = "arn:aws:iam::111122223333:role/knoggin-user-exec" }
}

override_resource {
  target = aws_iam_role.scheduler
  values = { arn = "arn:aws:iam::111122223333:role/knoggin-scheduler" }
}

override_resource {
  target = aws_lb.public
  values = { arn = "arn:aws:elasticloadbalancing:eu-west-1:111122223333:loadbalancer/app/knoggin-router/1" }
}

override_resource {
  target = aws_lb_target_group.router
  values = { arn = "arn:aws:elasticloadbalancing:eu-west-1:111122223333:targetgroup/knoggin-router/1" }
}

override_resource {
  target = aws_s3_bucket.snapshots
  values = { arn = "arn:aws:s3:::knoggin-snapshots-1", bucket = "knoggin-snapshots-1" }
}

override_resource {
  target = aws_launch_template.hosts
  values = { id = "lt-0123456789abcdef0" }
}

override_resource {
  target = aws_ecs_task_definition.user
  values = {
    arn                  = "arn:aws:ecs:eu-west-1:111122223333:task-definition/knoggin-user:1"
    arn_without_revision = "arn:aws:ecs:eu-west-1:111122223333:task-definition/knoggin-user"
  }
}

override_resource {
  target = aws_ecs_task_definition.lifecycle
  values = {
    arn                  = "arn:aws:ecs:eu-west-1:111122223333:task-definition/knoggin-lifecycle:1"
    arn_without_revision = "arn:aws:ecs:eu-west-1:111122223333:task-definition/knoggin-lifecycle"
  }
}

override_resource {
  target = aws_autoscaling_group.hosts
  values = { arn = "arn:aws:autoscaling:eu-west-1:111122223333:autoScalingGroup:0:autoScalingGroupName/knoggin-hosts" }
}

override_resource {
  target = aws_service_discovery_service.router
  values = { arn = "arn:aws:servicediscovery:eu-west-1:111122223333:service/srv-0123456789abcdef" }
}

# The mock gives every resource of a type the same ID, so the groups and domain lists that
# the tests tell apart get their own.
override_resource {
  target = aws_security_group.alb
  values = { id = "sg-alb" }
}

override_resource {
  target = aws_security_group.router
  values = { id = "sg-router" }
}

override_resource {
  target = aws_security_group.user
  values = { id = "sg-user" }
}

override_resource {
  target = aws_security_group.hosts
  values = { id = "sg-hosts" }
}

override_resource {
  target = aws_security_group.lifecycle
  values = { id = "sg-lifecycle" }
}

override_resource {
  target = aws_security_group.endpoints
  values = { id = "sg-endpoints" }
}

override_resource {
  target = aws_route53_resolver_firewall_domain_list.allow
  values = { id = "rslvr-fdl-allow" }
}

override_resource {
  target = aws_route53_resolver_firewall_domain_list.everything
  values = { id = "rslvr-fdl-everything" }
}

variables {
  name                       = "knoggin"
  region                     = "eu-west-1"
  public_url                 = "https://memory.example.com"
  certificate_arn            = "arn:aws:acm:eu-west-1:111122223333:certificate/test"
  image                      = "111122223333.dkr.ecr.eu-west-1.amazonaws.com/knoggin@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
  auth_issuer                = "https://auth.example.com/tenant"
  auth_web_client_id         = "client_test"
  auth_web_client_secret_arn = "arn:aws:secretsmanager:eu-west-1:111122223333:secret:web"
  internal_secret_arn        = "arn:aws:secretsmanager:eu-west-1:111122223333:secret:secret"
  internal_cert_arn          = "arn:aws:secretsmanager:eu-west-1:111122223333:secret:cert"
  internal_key_arn           = "arn:aws:secretsmanager:eu-west-1:111122223333:secret:key"
  admin_subjects             = ["user_admin"]
  allowed_emails             = ["admin@example.com"]
}

run "user_task_definition" {
  assert {
    condition     = aws_ecs_task_definition.user.task_role_arn == null && aws_ecs_task_definition.user.execution_role_arn == null
    error_message = "The user task definition must have no role."
  }
  assert {
    condition = (
      aws_ecs_task_definition.user.network_mode == "awsvpc" &&
      aws_ecs_task_definition.user.requires_compatibilities == toset(["EC2"]) &&
      one(aws_ecs_task_definition.user.runtime_platform).cpu_architecture == "ARM64" &&
      length(aws_ecs_task_definition.user.volume) == 0
    )
    error_message = "The user task runs on EC2 hosts, Arm64, in awsvpc mode, without volumes."
  }
  assert {
    condition     = jsondecode(aws_ecs_task_definition.user.container_definitions)[0].readonlyRootFilesystem == true
    error_message = "The root filesystem must be read-only."
  }
  assert {
    condition     = jsondecode(aws_ecs_task_definition.user.container_definitions)[0].linuxParameters.capabilities.drop == ["ALL"]
    error_message = "Every capability must be dropped."
  }
  assert {
    condition     = !contains(keys(jsondecode(aws_ecs_task_definition.user.container_definitions)[0].linuxParameters.capabilities), "add")
    error_message = "No capability may be added."
  }
  assert {
    condition     = jsondecode(aws_ecs_task_definition.user.container_definitions)[0].linuxParameters.maxSwap == 0
    error_message = "maxSwap must be 0."
  }
  assert {
    condition     = jsondecode(aws_ecs_task_definition.user.container_definitions)[0].user == "65532:65532"
    error_message = "The container must run as 65532:65532."
  }
  assert {
    condition = [
      for u in jsondecode(aws_ecs_task_definition.user.container_definitions)[0].ulimits : [u.softLimit, u.hardLimit] if u.name == "core"
    ] == [[0, 0]]
    error_message = "The core limit must be 0."
  }
  # Unconfirmed on ECS: drop this assertion with the line if ECS cannot start the task.
  assert {
    condition     = jsondecode(aws_ecs_task_definition.user.container_definitions)[0].dockerSecurityOptions == ["no-new-privileges"]
    error_message = "The container must carry no-new-privileges."
  }
  assert {
    condition = (
      jsondecode(aws_ecs_task_definition.user.container_definitions)[0].privileged == false &&
      jsondecode(aws_ecs_task_definition.user.container_definitions)[0].memory == 1536 &&
      jsondecode(aws_ecs_task_definition.user.container_definitions)[0].stopTimeout == 120 &&
      length(setintersection(keys(jsondecode(aws_ecs_task_definition.user.container_definitions)[0]), ["environment", "secrets", "mountPoints"])) == 0
    )
    error_message = "Not privileged, 1,536 MiB, a 120-second stop, and no environment, secret or mount of its own."
  }
}

run "kms" {
  assert {
    condition = [
      for s in jsondecode(aws_iam_role_policy.router.policy).Statement : try(s.Condition, {}) if anytrue([for a in flatten([s.Action]) : startswith(a, "kms:")])
      ] == [{
        "ForAnyValue:StringEquals"  = { "kms:EncryptionContextKeys" = ["knoggin:store"] }
        "ForAllValues:StringEquals" = { "kms:EncryptionContextKeys" = ["knoggin:store", "knoggin:generation"] }
    }]
    error_message = "The router's KMS statement requires knoggin:store and allows no context key but knoggin:store and knoggin:generation."
  }
  assert {
    condition = {
      for s in jsondecode(aws_kms_key.master.policy).Statement : s.Sid => jsonencode([s.Principal.AWS, s.Action, s.Condition])
      if s.Principal.AWS != "arn:aws:iam::111122223333:root"
      } == {
      RouterUsesKey = jsonencode([aws_iam_role.router.arn, ["kms:GenerateDataKey", "kms:Decrypt"], {
        "ForAnyValue:StringEquals"  = { "kms:EncryptionContextKeys" = ["knoggin:store"] }
        "ForAllValues:StringEquals" = { "kms:EncryptionContextKeys" = ["knoggin:store", "knoggin:generation"] }
      }])
      LifecycleOpensStateKey = jsonencode([aws_iam_role.lifecycle.arn, "kms:Decrypt", {
        StringEquals = {
          "kms:EncryptionContext:knoggin:store"      = "00000000-0000-0000-0000-000000000001"
          "kms:EncryptionContext:knoggin:generation" = "0"
        }
        "ForAllValues:StringEquals" = { "kms:EncryptionContextKeys" = ["knoggin:store", "knoggin:generation"] }
      }])
    }
    error_message = "Beside the account root, the key policy lets the router use store keys and the lifecycle task open the state key, under the same conditions as their roles."
  }
  # No principal but the router's task role, and the lifecycle role for the state key,
  # may use the key.
  assert {
    condition = alltrue([
      for s in jsondecode(aws_kms_key.master.policy).Statement : contains([aws_iam_role.router.arn, aws_iam_role.lifecycle.arn], s.Principal.AWS)
      if s.Effect == "Allow" && anytrue([for a in flatten([s.Action]) : can(regex("\\*|^kms:(Decrypt|Encrypt|GenerateDataKey|ReEncrypt|CreateGrant)", a))])
    ])
    error_message = "Only the router's task role and the lifecycle role may use the key."
  }
  # The account root manages the key without any use action or wildcard.
  assert {
    condition = alltrue([
      for s in jsondecode(aws_kms_key.master.policy).Statement : alltrue([
        for a in flatten([s.Action]) : !can(regex("\\*|^kms:(Decrypt|GenerateDataKey|Encrypt|ReEncrypt|CreateGrant|Create)", a))
      ]) if s.Principal.AWS == "arn:aws:iam::111122223333:root"
    ])
    error_message = "The account root statement may hold none of Decrypt, GenerateDataKey*, Encrypt, ReEncrypt*, CreateGrant, Create* or kms:*."
  }
  assert {
    condition     = length([for s in jsondecode(aws_kms_key.master.policy).Statement : s if s.Principal.AWS == "arn:aws:iam::111122223333:root"]) == 1
    error_message = "The key policy must keep one statement for the account root."
  }
  assert {
    condition     = aws_kms_key.master.enable_key_rotation && aws_kms_key.master.rotation_period_in_days == 365
    error_message = "Yearly rotation must be on."
  }
}

run "network_rules" {
  assert {
    condition = [
      for r in aws_vpc_security_group_ingress_rule.this : jsonencode([r.ip_protocol, r.from_port, r.to_port, r.referenced_security_group_id, r.cidr_ipv4, r.prefix_list_id])
      if r.security_group_id == aws_security_group.user.id
    ] == [jsonencode(["tcp", 8443, 8443, aws_security_group.router.id, null, null])]
    error_message = "User containers accept TCP 8443 from the router's group and nothing else."
  }
  assert {
    condition = toset([
      for r in aws_vpc_security_group_egress_rule.this : jsonencode([r.ip_protocol, r.from_port, r.to_port, r.referenced_security_group_id, r.cidr_ipv4, r.prefix_list_id])
      if r.security_group_id == aws_security_group.user.id
      ]) == toset([
      jsonencode(["tcp", 443, 443, null, null, aws_vpc_endpoint.s3.prefix_list_id]),
      jsonencode(["tcp", 8443, 8443, aws_security_group.router.id, null, null]),
    ])
    error_message = "User containers may reach only the S3 prefix list on 443 and the router's group on 8443."
  }
  assert {
    condition = length(concat(
      [for r in aws_vpc_security_group_ingress_rule.this : r if r.security_group_id == aws_security_group.user.id && r.referenced_security_group_id == aws_security_group.user.id],
      [for r in aws_vpc_security_group_egress_rule.this : r if r.security_group_id == aws_security_group.user.id && r.referenced_security_group_id == aws_security_group.user.id],
    )) == 0
    error_message = "No rule of the user group may name the group itself."
  }
  assert {
    condition     = length(aws_security_group.user.ingress) == 0 && length(aws_security_group.user.egress) == 0
    error_message = "The user group holds no inline rule."
  }
  assert {
    condition     = length(aws_default_security_group.this.ingress) == 0 && length(aws_default_security_group.this.egress) == 0
    error_message = "The VPC's default group has every rule removed."
  }
  assert {
    condition     = length([for r in aws_vpc_security_group_ingress_rule.this : r if r.security_group_id == aws_security_group.hosts[0].id || r.security_group_id == aws_security_group.lifecycle.id]) == 0
    error_message = "The hosts and the lifecycle task accept no inbound traffic."
  }
}

run "s3_endpoint" {
  assert {
    condition = toset([
      for r in flatten([for s in jsondecode(aws_vpc_endpoint.s3.policy).Statement : s.Resource]) : regex("^arn:aws:s3:::([^/]+)", r)[0]
    ]) == toset([aws_s3_bucket.snapshots.bucket, "prod-eu-west-1-starport-layer-bucket"])
    error_message = "The S3 endpoint's policy names only the deployment's bucket and the registry's layer bucket."
  }
  assert {
    condition = [
      for s in jsondecode(aws_vpc_endpoint.s3.policy).Statement : jsonencode([s.Effect, s.Action, s.Resource, s.Condition])
      if contains(flatten([s.Resource]), aws_s3_bucket.snapshots.arn)
      ] == [
      jsonencode(["Allow", ["s3:ListBucket", "s3:GetObject", "s3:PutObject"], [aws_s3_bucket.snapshots.arn, "${aws_s3_bucket.snapshots.arn}/*"],
      { ArnEquals = { "aws:PrincipalArn" = aws_iam_role.router.arn } }]),
      jsonencode(["Allow", ["s3:ListBucket", "s3:DeleteObject"], [aws_s3_bucket.snapshots.arn, "${aws_s3_bucket.snapshots.arn}/*"],
      { ArnEquals = { "aws:PrincipalArn" = aws_iam_role.lifecycle.arn } }]),
    ]
    error_message = "Only the router's role (list, read, upload) and the lifecycle task's role (list, delete) reach the bucket."
  }
  assert {
    condition = [
      for s in jsondecode(aws_vpc_endpoint.s3.policy).Statement : s.Condition.ArnEquals["aws:PrincipalArn"] if contains(flatten([s.Action]), "s3:DeleteObject")
    ] == [aws_iam_role.lifecycle.arn]
    error_message = "Through the endpoint only the lifecycle task's role may delete."
  }
  assert {
    condition = (
      aws_s3_bucket_versioning.snapshots.versioning_configuration[0].status == "Disabled" &&
      aws_s3_bucket_public_access_block.snapshots.block_public_acls &&
      aws_s3_bucket_public_access_block.snapshots.block_public_policy &&
      aws_s3_bucket_public_access_block.snapshots.ignore_public_acls &&
      aws_s3_bucket_public_access_block.snapshots.restrict_public_buckets
    )
    error_message = "The bucket has versioning off and public access blocked."
  }
}

run "dns_firewall" {
  assert {
    condition = (
      aws_route53_resolver_firewall_rule_group_association.this.vpc_id == aws_vpc.this.id &&
      aws_route53_resolver_firewall_rule_group_association.this.firewall_rule_group_id == aws_route53_resolver_firewall_rule_group.this.id
    )
    error_message = "The rule group is attached to the VPC."
  }
  assert {
    condition = [
      for r in aws_route53_resolver_firewall_rule.this : [r.action, r.firewall_domain_list_id]
      if r.priority == max([for x in aws_route53_resolver_firewall_rule.this : x.priority]...)
    ] == [["BLOCK", aws_route53_resolver_firewall_domain_list.everything.id]]
    error_message = "The last rule blocks."
  }
  assert {
    condition     = aws_route53_resolver_firewall_domain_list.everything.domains == toset(["*"])
    error_message = "The last rule's list matches every name."
  }
  assert {
    condition     = alltrue([for r in aws_route53_resolver_firewall_rule.this : r.firewall_rule_group_id == aws_route53_resolver_firewall_rule_group.this.id])
    error_message = "Every rule belongs to the attached group."
  }
  assert {
    condition = aws_route53_resolver_firewall_domain_list.allow.domains == toset([
      "amazonaws.com", "*.amazonaws.com", "knoggin.internal", "*.knoggin.internal", "auth.example.com",
    ])
    error_message = "The allow list holds AWS names, the internal zone and the issuer's host, and nothing else."
  }
}

run "router_permissions" {
  assert {
    condition = [
      for s in jsondecode(aws_iam_role_policy.router.policy).Statement : s.Condition if contains(flatten([s.Action]), "s3:PutObject")
    ] == [{ Null = { "s3:if-none-match" = "false" } }]
    error_message = "The router's S3 upload must carry the create-only condition."
  }
  assert {
    condition = alltrue([
      for a in flatten([for s in jsondecode(aws_iam_role_policy.router.policy).Statement : s.Action]) : !can(regex("\\*|Delete", a)) || a == "dynamodb:DeleteItem"
    ])
    error_message = "The router may not delete objects, and holds no wildcard action."
  }
  assert {
    condition = alltrue([
      for s in jsondecode(aws_iam_role_policy.router.policy).Statement : try(s.Condition.ArnEquals["ecs:cluster"], "") == aws_ecs_cluster.this.arn
      if anytrue([for a in flatten([s.Action]) : startswith(a, "ecs:")]) && !contains(flatten([s.Action]), "ecs:TagResource")
    ])
    error_message = "Every ECS statement of the router but the tagging one carries the condition ecs:cluster."
  }
  # TagResource on a task has no ecs:cluster key; the task ARN keeps it to this cluster.
  assert {
    condition = [
      for s in jsondecode(aws_iam_role_policy.router.policy).Statement : [s.Action, s.Resource, s.Condition]
      if contains(flatten([s.Action]), "ecs:TagResource")
    ] == [["ecs:TagResource", "arn:aws:ecs:eu-west-1:111122223333:task/knoggin/*", { StringEquals = { "ecs:CreateAction" = "RunTask" } }]]
    error_message = "The router tags only the tasks it starts, and only in this cluster."
  }
  assert {
    condition     = !contains(flatten([for s in jsondecode(aws_iam_role_policy.router.policy).Statement : s.Action]), "dynamodb:PutItem")
    error_message = "The router has no PutItem."
  }
  assert {
    condition = toset(flatten([
      for s in jsondecode(aws_iam_role_policy.router.policy).Statement : [
        for a in flatten([s.Action]) : jsonencode([s.Effect, a, s.Resource]) if startswith(a, "dynamodb:")
      ]
      ])) == toset(concat([for a in ["GetItem", "Query", "Scan", "UpdateItem", "DeleteItem", "ConditionCheckItem"] :
      jsonencode(["Allow", "dynamodb:${a}", aws_dynamodb_table.state.arn])
    ], [jsonencode(["Deny", "dynamodb:DeleteItem", aws_dynamodb_table.state.arn])]))
    error_message = "The router's DynamoDB actions are exactly GetItem, Query, Scan, UpdateItem, DeleteItem and ConditionCheckItem on the table, and one deny of DeleteItem."
  }
  assert {
    condition = [
      for s in jsondecode(aws_iam_role_policy.router.policy).Statement : [s.Action, s.Resource, s.Condition] if s.Effect == "Deny"
    ] == [["dynamodb:DeleteItem", aws_dynamodb_table.state.arn, { "ForAnyValue:StringEquals" = { "dynamodb:LeadingKeys" = ["meta", "state-key"] } }]]
    error_message = "A deny keeps the router's DeleteItem away from the partitions meta and state-key."
  }
}

run "lifecycle_permissions" {
  assert {
    condition = [
      for s in jsondecode(aws_iam_role_policy.lifecycle.policy).Statement : jsonencode([s.Effect, s.Action, s.Resource, s.Condition])
      if anytrue([for a in flatten([s.Action]) : startswith(a, "kms:")])
      ] == [jsonencode(["Allow", "kms:Decrypt", aws_kms_key.master.arn, {
        StringEquals = {
          "kms:EncryptionContext:knoggin:store"      = "00000000-0000-0000-0000-000000000001"
          "kms:EncryptionContext:knoggin:generation" = "0"
        }
        "ForAllValues:StringEquals" = { "kms:EncryptionContextKeys" = ["knoggin:store", "knoggin:generation"] }
    }])]
    error_message = "The lifecycle role's one KMS right is kms:Decrypt of the state key, on this deployment's key."
  }
  assert {
    condition = toset(flatten([
      for s in jsondecode(aws_iam_role_policy.lifecycle.policy).Statement : s.Action if s.Effect == "Allow" && s.Resource == aws_dynamodb_table.state.arn
    ])) == toset(["dynamodb:GetItem", "dynamodb:Query", "dynamodb:DeleteItem"])
    error_message = "On the table the lifecycle role has exactly GetItem, Query and DeleteItem."
  }
  assert {
    condition = [
      for s in jsondecode(aws_iam_role_policy.lifecycle.policy).Statement : [s.Action, s.Resource, s.Condition] if s.Effect == "Deny"
    ] == [["dynamodb:DeleteItem", aws_dynamodb_table.state.arn, { "ForAnyValue:StringEquals" = { "dynamodb:LeadingKeys" = ["meta", "state-key"] } }]]
    error_message = "A deny keeps DeleteItem away from the partitions meta and state-key."
  }
  assert {
    condition = { for e in jsondecode(aws_ecs_task_definition.lifecycle.container_definitions)[0].environment : e.name => e.value if startswith(e.name, "KNOGGIN_KEYS__") } == {
      KNOGGIN_KEYS__PROVIDER   = "kms"
      KNOGGIN_KEYS__KMS_KEY_ID = aws_kms_key.master.arn
    }
    error_message = "The lifecycle task names the KMS key it opens the state key with."
  }
  assert {
    condition     = jsondecode(aws_ecs_task_definition.lifecycle.container_definitions)[0].command == ["lifecycle"]
    error_message = "The lifecycle task runs the command lifecycle."
  }
  assert {
    condition = (
      aws_scheduler_schedule.lifecycle.schedule_expression == "rate(10 minutes)" &&
      one(one(aws_scheduler_schedule.lifecycle.target).ecs_parameters).task_count == 1 &&
      one(one(one(aws_scheduler_schedule.lifecycle.target).ecs_parameters).network_configuration).security_groups == toset([aws_security_group.lifecycle.id])
    )
    error_message = "One lifecycle task every 10 minutes, in its own security group."
  }
}

run "scheduler_pass_role" {
  assert {
    condition = [
      for s in jsondecode(aws_iam_role_policy.scheduler.policy).Statement : [s.Resource, s.Condition] if contains(flatten([s.Action]), "iam:PassRole")
      ] == [[
        [aws_iam_role.lifecycle.arn, aws_iam_role.lifecycle_execution.arn],
        { StringEquals = { "iam:PassedToService" = "ecs-tasks.amazonaws.com" } },
    ]]
    error_message = "iam:PassRole names the lifecycle task's two roles and one service."
  }
}

run "state_table" {
  assert {
    condition     = one(aws_dynamodb_table.state.ttl).attribute_name == "expires" && one(aws_dynamodb_table.state.ttl).enabled
    error_message = "The table's time-to-live attribute is expires."
  }
  assert {
    condition = (
      aws_dynamodb_table.state.billing_mode == "PAY_PER_REQUEST" &&
      aws_dynamodb_table.state.hash_key == "pk" && aws_dynamodb_table.state.range_key == "sk" &&
      one(aws_dynamodb_table.state.point_in_time_recovery).enabled
    )
    error_message = "On-demand, keys pk and sk, point-in-time recovery on."
  }
}

run "load_balancer" {
  assert {
    condition     = alltrue([for l in aws_lb.public.access_logs : !l.enabled])
    error_message = "The load balancer's access logs stay off."
  }
  assert {
    condition = (
      aws_lb.public.idle_timeout == 300 &&
      one(aws_lb_target_group.router.health_check).path == "/readyz" &&
      aws_lb_target_group.router.port == 8080
    )
    error_message = "Idle timeout 300 s; target port 8080 with the health check GET /readyz."
  }
}

run "hosts" {
  assert {
    condition = alltrue([for line in [
      "ECS_CLUSTER=knoggin",
      "ECS_AWSVPC_BLOCK_IMDS=true",
      "ECS_DISABLE_PRIVILEGED=true",
      "ECS_TASK_PIDS_LIMIT=256",
      "ECS_IMAGE_PULL_BEHAVIOR=prefer-cached",
      "ECS_RESERVED_MEMORY=512",
      "ECS_CONTAINER_STOP_TIMEOUT=120s",
      "kernel.core_pattern=|/bin/false",
    ] : contains(split("\n", base64decode(aws_launch_template.hosts[0].user_data)), line)])
    error_message = "The user data writes every ecs.config line and the core pattern."
  }
  assert {
    condition = (
      one(aws_launch_template.hosts[0].metadata_options).http_tokens == "required" &&
      one(aws_launch_template.hosts[0].metadata_options).http_put_response_hop_limit == 1
    )
    error_message = "The hosts require metadata tokens with a hop limit of 1."
  }
  assert {
    condition     = aws_launch_template.hosts[0].key_name == null && one(one(aws_launch_template.hosts[0].block_device_mappings).ebs).encrypted == "true"
    error_message = "No SSH key; an encrypted root volume."
  }
  assert {
    condition = (
      aws_ecs_account_setting_default.trunking[0].name == "awsvpcTrunking" && aws_ecs_account_setting_default.trunking[0].value == "enabled" &&
      one(one(aws_ecs_capacity_provider.hosts[0].auto_scaling_group_provider).managed_scaling).target_capacity == 100 &&
      one(aws_ecs_capacity_provider.hosts[0].auto_scaling_group_provider).managed_termination_protection == "ENABLED" &&
      one(aws_ecs_capacity_provider.hosts[0].auto_scaling_group_provider).managed_draining == "ENABLED"
    )
    error_message = "Trunking on; managed scaling at 100, termination protection and draining on."
  }
}

run "host_role" {
  assert {
    condition = length(setintersection(
      flatten([for s in jsondecode(aws_iam_role_policy.hosts[0].policy).Statement : s.Action]),
      ["ecs:CreateCluster", "ecs:UpdateContainerInstancesState", "ecs:DeregisterContainerInstance"],
    )) == 0
    error_message = "The host role may not create clusters, drain or deregister hosts."
  }
  assert {
    condition     = alltrue([for a in flatten([for s in jsondecode(aws_iam_role_policy.hosts[0].policy).Statement : s.Action]) : !strcontains(a, "*")])
    error_message = "The host role holds no wildcard action."
  }
  # Every ECS resource is this cluster or one of its container instances; the one action
  # that supports no resource is the only one on "*".
  assert {
    condition = alltrue(flatten([
      for s in jsondecode(aws_iam_role_policy.hosts[0].policy).Statement : [
        for r in flatten([s.Resource]) : (
          r == aws_ecs_cluster.this.arn ||
          r == "arn:aws:ecs:eu-west-1:111122223333:container-instance/knoggin/*" ||
          (r == "*" && flatten([s.Action]) == ["ecs:DiscoverPollEndpoint"])
        )
      ] if anytrue([for a in flatten([s.Action]) : startswith(a, "ecs:")])
    ]))
    error_message = "The host role names only this cluster."
  }
  assert {
    condition = [
      for s in jsondecode(aws_iam_role_policy.hosts[0].policy).Statement : s.Condition if contains(flatten([s.Action]), "ecs:TagResource")
    ] == [{ StringEquals = { "ecs:CreateAction" = "RegisterContainerInstance" } }]
    error_message = "ecs:TagResource only under ecs:CreateAction = RegisterContainerInstance."
  }
  assert {
    condition = [
      for s in jsondecode(aws_iam_role_policy.hosts[0].policy).Statement : s.Resource if anytrue([for a in flatten([s.Action]) : startswith(a, "logs:")])
    ] == ["${aws_cloudwatch_log_group.this["user"].arn}:*"]
    error_message = "The host role writes the user log group only."
  }
  assert {
    condition = [
      for s in jsondecode(aws_iam_role_policy.hosts[0].policy).Statement : s.Resource if contains(flatten([s.Action]), "ecr:BatchGetImage")
    ] == ["arn:aws:ecr:eu-west-1:111122223333:repository/knoggin"]
    error_message = "The hosts pull only from the deployment's repository."
  }
}

run "router_config" {
  assert {
    condition = (
      aws_ecs_task_definition.router.requires_compatibilities == toset(["FARGATE"]) &&
      aws_ecs_task_definition.router.cpu == "512" && aws_ecs_task_definition.router.memory == "1024" &&
      aws_ecs_service.router.desired_count == 2 && aws_ecs_service.router.launch_type == "FARGATE"
    )
    error_message = "Two routers on Fargate, 0.5 vCPU and 1 GB each."
  }
  assert {
    condition = { for e in jsondecode(aws_ecs_task_definition.router.container_definitions)[0].environment : e.name => e.value if contains([
      "KNOGGIN_SERVER__TRUSTED_PROXIES", "KNOGGIN_SERVER__IMAGE_DIGEST", "KNOGGIN_CONTAINERS__MEMORY_MIB",
      "KNOGGIN_CONTAINERS__MAX", "KNOGGIN_LAUNCHER__ECS__TASK_DEFINITION", "KNOGGIN_INTERNAL__ROUTER_URL",
      ], e.name) } == {
      KNOGGIN_SERVER__TRUSTED_PROXIES        = "10.0.240.0/24,10.0.241.0/24"
      KNOGGIN_SERVER__IMAGE_DIGEST           = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
      KNOGGIN_CONTAINERS__MEMORY_MIB         = "1536"
      KNOGGIN_CONTAINERS__MAX                = "40"
      KNOGGIN_LAUNCHER__ECS__TASK_DEFINITION = aws_ecs_task_definition.user.arn
      KNOGGIN_INTERNAL__ROUTER_URL           = "https://router.knoggin.internal:8443"
    }
    error_message = "The router's config: the load balancer's subnets, the digest, one memory value for both, 4 hosts of 10."
  }
  assert {
    condition = toset([for e in jsondecode(aws_ecs_task_definition.router.container_definitions)[0].secrets : e.name]) == toset([
      "KNOGGIN_AUTH__WEB_CLIENT_SECRET", "KNOGGIN_INTERNAL__SECRET", "KNOGGIN_INTERNAL__CERT", "KNOGGIN_INTERNAL__KEY",
    ])
    error_message = "The four secrets come from Secrets Manager."
  }
}

run "sizing_interface_cap" {
  variables {
    instance_type        = "m8g.2xlarge"
    container_memory_mib = 512
  }
  # 32 GiB less 2 GiB fits 60 at 512 MiB, but the interface cap is 40.
  assert {
    condition     = [for e in jsondecode(aws_ecs_task_definition.router.container_definitions)[0].environment : e.value if e.name == "KNOGGIN_CONTAINERS__MAX"] == ["160"]
    error_message = "containers.max is max_hosts times the smaller of memory fit and interface cap."
  }
  assert {
    condition     = jsondecode(aws_ecs_task_definition.user.container_definitions)[0].memory == 512
    error_message = "One variable sets the task's memory and containers.memory_mib."
  }
}

run "sizing_unknown_type" {
  command = plan
  variables {
    instance_type = "c8g.xlarge"
  }
  expect_failures = [aws_ecs_task_definition.router]
}

run "sizing_unknown_type_with_count" {
  variables {
    instance_type       = "c8g.xlarge"
    containers_per_host = 6
    max_hosts           = 3
  }
  assert {
    condition     = [for e in jsondecode(aws_ecs_task_definition.router.container_definitions)[0].environment : e.value if e.name == "KNOGGIN_CONTAINERS__MAX"] == ["18"]
    error_message = "containers_per_host is used for a type outside the table."
  }
}

run "no_admin" {
  command = plan
  variables {
    admin_subjects = []
  }
  expect_failures = [aws_ecs_task_definition.router]
}

run "image_elsewhere" {
  command = plan
  variables {
    image = "444455556666.dkr.ecr.eu-west-1.amazonaws.com/knoggin@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
  }
  expect_failures = [aws_ecs_task_definition.user]
}

run "ec2_has_no_fargate_parts" {
  assert {
    condition = (
      length(aws_iam_role.user_execution) == 0 && length(aws_iam_role_policy.user_execution) == 0 &&
      length(aws_security_group.endpoints) == 0 && length(aws_vpc_endpoint.fargate) == 0
    )
    error_message = "On ec2 there is no user execution role, no endpoint group and no interface endpoint."
  }
  assert {
    condition = (
      !contains(keys(aws_vpc_security_group_egress_rule.this), "user_endpoints") &&
      length([for k in keys(aws_vpc_security_group_ingress_rule.this) : k if startswith(k, "endpoints_")]) == 0
    )
    error_message = "On ec2 no rule names the endpoint group."
  }
  assert {
    condition     = !contains(flatten([for s in jsondecode(aws_iam_role_policy.router.policy).Statement : s.Action]), "iam:PassRole")
    error_message = "On ec2 the router passes no role."
  }
  assert {
    condition = (
      aws_ecs_cluster_capacity_providers.this.capacity_providers == toset(["knoggin-hosts"]) &&
      one(aws_ecs_cluster_capacity_providers.this.default_capacity_provider_strategy).capacity_provider == "knoggin-hosts" &&
      [for e in jsondecode(aws_ecs_task_definition.router.container_definitions)[0].environment : e.value if e.name == "KNOGGIN_LAUNCHER__ECS__CAPACITY_PROVIDER"] == ["knoggin-hosts"]
    )
    error_message = "On ec2 the cluster and the router use the hosts' capacity provider only."
  }
}

run "fargate_user_task" {
  variables {
    user_compute         = "fargate"
    max_containers       = 50
    container_memory_mib = 2048
  }
  assert {
    condition = (
      aws_ecs_task_definition.user.requires_compatibilities == toset(["FARGATE"]) &&
      aws_ecs_task_definition.user.cpu == "512" && aws_ecs_task_definition.user.memory == "2048" &&
      aws_ecs_task_definition.user.network_mode == "awsvpc" &&
      one(aws_ecs_task_definition.user.runtime_platform).cpu_architecture == "ARM64" &&
      length(aws_ecs_task_definition.user.volume) == 0
    )
    error_message = "The user task runs on Fargate, Arm64, in awsvpc mode, without volumes, with 0.5 vCPU and 2,048 MiB."
  }
  assert {
    condition = (
      aws_ecs_task_definition.user.task_role_arn == null &&
      aws_ecs_task_definition.user.execution_role_arn == aws_iam_role.user_execution[0].arn
    )
    error_message = "The user task has no task role, and the user execution role as its execution role."
  }
  assert {
    condition = (
      jsonencode(jsondecode(aws_ecs_task_definition.user.container_definitions)[0].linuxParameters) == jsonencode({ capabilities = { drop = ["ALL"] } }) &&
      jsonencode(jsondecode(aws_ecs_task_definition.user.container_definitions)[0].ulimits) == jsonencode([{ name = "nofile", softLimit = 8192, hardLimit = 8192 }])
    )
    error_message = "Every capability dropped and none added; no swap setting; nofile is the only limit."
  }
  assert {
    condition     = length(setintersection(keys(jsondecode(aws_ecs_task_definition.user.container_definitions)[0]), ["cpu", "dockerSecurityOptions", "environment", "secrets", "mountPoints"])) == 0
    error_message = "No container CPU share, no Docker security options, and no environment, secret or mount of its own."
  }
  assert {
    condition = (
      jsondecode(aws_ecs_task_definition.user.container_definitions)[0].readonlyRootFilesystem == true &&
      jsondecode(aws_ecs_task_definition.user.container_definitions)[0].privileged == false &&
      jsondecode(aws_ecs_task_definition.user.container_definitions)[0].user == "65532:65532" &&
      jsondecode(aws_ecs_task_definition.user.container_definitions)[0].memory == 2048 &&
      jsondecode(aws_ecs_task_definition.user.container_definitions)[0].stopTimeout == 120 &&
      jsondecode(aws_ecs_task_definition.user.container_definitions)[0].logConfiguration.options["awslogs-group"] == aws_cloudwatch_log_group.this["user"].name
    )
    error_message = "Read-only root, not privileged, 65532:65532, 2,048 MiB, a 120-second stop, logs to the user log group."
  }
}

run "fargate_has_no_hosts" {
  variables {
    user_compute         = "fargate"
    max_containers       = 50
    container_memory_mib = 2048
  }
  assert {
    condition = (
      length(aws_launch_template.hosts) == 0 && length(aws_autoscaling_group.hosts) == 0 &&
      length(aws_ecs_account_setting_default.trunking) == 0 && length(aws_ecs_capacity_provider.hosts) == 0 &&
      length(aws_iam_role.hosts) == 0 && length(aws_iam_instance_profile.hosts) == 0 &&
      length(aws_iam_role_policy.hosts) == 0 && length(aws_security_group.hosts) == 0
    )
    error_message = "On fargate there are no hosts, no host role, no host group and no trunking setting."
  }
  assert {
    condition     = !contains(keys(aws_vpc_security_group_egress_rule.this), "hosts_https")
    error_message = "On fargate there is no host egress rule."
  }
  assert {
    condition = (
      aws_ecs_cluster_capacity_providers.this.capacity_providers == toset(["FARGATE"]) &&
      one(aws_ecs_cluster_capacity_providers.this.default_capacity_provider_strategy).capacity_provider == "FARGATE"
    )
    error_message = "On fargate the cluster's only capacity provider is FARGATE."
  }
}

run "fargate_network" {
  variables {
    user_compute         = "fargate"
    max_containers       = 50
    container_memory_mib = 2048
  }
  assert {
    condition = toset([
      for r in aws_vpc_security_group_egress_rule.this : jsonencode([r.ip_protocol, r.from_port, r.to_port, r.referenced_security_group_id, r.cidr_ipv4, r.prefix_list_id])
      if r.security_group_id == aws_security_group.user.id
      ]) == toset([
      jsonencode(["tcp", 443, 443, null, null, aws_vpc_endpoint.s3.prefix_list_id]),
      jsonencode(["tcp", 8443, 8443, aws_security_group.router.id, null, null]),
      jsonencode(["tcp", 443, 443, aws_security_group.endpoints[0].id, null, null]),
    ])
    error_message = "User containers may reach only the S3 prefix list and the endpoint group on 443, and the router's group on 8443."
  }
  assert {
    condition = [
      for r in aws_vpc_security_group_ingress_rule.this : jsonencode([r.ip_protocol, r.from_port, r.to_port, r.referenced_security_group_id, r.cidr_ipv4, r.prefix_list_id])
      if r.security_group_id == aws_security_group.user.id
    ] == [jsonencode(["tcp", 8443, 8443, aws_security_group.router.id, null, null])]
    error_message = "User containers accept TCP 8443 from the router's group and nothing else."
  }
  assert {
    condition = toset([
      for r in aws_vpc_security_group_ingress_rule.this : jsonencode([r.ip_protocol, r.from_port, r.to_port, r.referenced_security_group_id, r.cidr_ipv4, r.prefix_list_id])
      if r.security_group_id == aws_security_group.endpoints[0].id
      ]) == toset([for g in [aws_security_group.user.id, aws_security_group.router.id, aws_security_group.lifecycle.id] :
      jsonencode(["tcp", 443, 443, g, null, null])
    ])
    error_message = "The endpoints accept exactly 443 from the user, router and lifecycle groups."
  }
  assert {
    condition     = length([for r in aws_vpc_security_group_egress_rule.this : r if r.security_group_id == aws_security_group.endpoints[0].id]) == 0
    error_message = "The endpoint group has no egress rule."
  }
  assert {
    condition = (
      toset([for e in aws_vpc_endpoint.fargate : e.service_name]) == toset(["com.amazonaws.eu-west-1.ecr.api", "com.amazonaws.eu-west-1.ecr.dkr", "com.amazonaws.eu-west-1.logs"]) &&
      alltrue([for e in aws_vpc_endpoint.fargate : (
        e.vpc_endpoint_type == "Interface" && e.private_dns_enabled &&
        e.security_group_ids == toset([aws_security_group.endpoints[0].id]) &&
        e.subnet_ids == toset(aws_subnet.private[*].id)
      )])
    )
    error_message = "Three interface endpoints (ecr.api, ecr.dkr, logs) in the private subnets, with private DNS and the endpoint group."
  }
  assert {
    condition = alltrue([for e in aws_vpc_endpoint.fargate : [
      for s in jsondecode(e.policy).Statement : jsonencode([s.Effect, s.Principal, s.Condition])
    ] == [jsonencode(["Allow", "*", { StringEquals = { "aws:PrincipalAccount" = "111122223333" } }])]])
    error_message = "Each endpoint lets through only principals of this account."
  }
}

run "fargate_router" {
  variables {
    user_compute         = "fargate"
    max_containers       = 50
    container_memory_mib = 2048
  }
  assert {
    condition = { for e in jsondecode(aws_ecs_task_definition.router.container_definitions)[0].environment : e.name => e.value if contains([
      "KNOGGIN_LAUNCHER__ECS__CAPACITY_PROVIDER", "KNOGGIN_CONTAINERS__MAX", "KNOGGIN_CONTAINERS__MEMORY_MIB",
      ], e.name) } == {
      KNOGGIN_LAUNCHER__ECS__CAPACITY_PROVIDER = "FARGATE"
      KNOGGIN_CONTAINERS__MAX                  = "50"
      KNOGGIN_CONTAINERS__MEMORY_MIB           = "2048"
    }
    error_message = "The router launches on FARGATE, with containers.max from max_containers and the task's memory."
  }
  assert {
    condition = [
      for s in jsondecode(aws_iam_role_policy.router.policy).Statement : jsonencode([s.Sid, s.Effect, s.Resource, s.Condition])
      if contains(flatten([s.Action]), "iam:PassRole")
      ] == [jsonencode([
        "PassUserExecutionRole", "Allow", aws_iam_role.user_execution[0].arn,
        { StringEquals = { "iam:PassedToService" = "ecs-tasks.amazonaws.com" } },
    ])]
    error_message = "The router passes the user execution role only, to ECS tasks only."
  }
  assert {
    condition = alltrue([
      for a in flatten([for s in jsondecode(aws_iam_role_policy.router.policy).Statement : s.Action]) : !can(regex("\\*|Delete", a)) || a == "dynamodb:DeleteItem"
    ])
    error_message = "The router may not delete objects, and holds no wildcard action."
  }
}

run "fargate_user_execution_role" {
  variables {
    user_compute         = "fargate"
    max_containers       = 50
    container_memory_mib = 2048
  }
  assert {
    condition = toset(flatten([
      for s in jsondecode(aws_iam_role_policy.user_execution[0].policy).Statement : [
        for a in flatten([s.Action]) : jsonencode([s.Effect, a, s.Resource, try(s.Condition, null)])
      ]
      ])) == toset(concat(
      [jsonencode(["Allow", "ecr:GetAuthorizationToken", "*", null])],
      [for a in ["BatchCheckLayerAvailability", "GetDownloadUrlForLayer", "BatchGetImage"] :
      jsonencode(["Allow", "ecr:${a}", "arn:aws:ecr:eu-west-1:111122223333:repository/knoggin", null])],
      [for a in ["CreateLogStream", "PutLogEvents"] :
      jsonencode(["Allow", "logs:${a}", "${aws_cloudwatch_log_group.this["user"].arn}:*", null])],
    ))
    error_message = "The user execution role pulls from the deployment's repository and writes the user log group, and nothing else."
  }
  assert {
    condition = [
      for s in jsondecode(aws_iam_role.user_execution[0].assume_role_policy).Statement : jsonencode([s.Effect, s.Principal, s.Action, s.Condition])
      ] == [jsonencode([
        "Allow", { Service = "ecs-tasks.amazonaws.com" }, "sts:AssumeRole",
        { StringEquals = { "aws:SourceAccount" = "111122223333" } },
    ])]
    error_message = "Only ECS tasks of this account may take the user execution role."
  }
}

run "fargate_refuses_a_memory_size_it_does_not_offer" {
  command = plan
  variables {
    user_compute   = "fargate"
    max_containers = 50
  }
  expect_failures = [aws_ecs_task_definition.user]
}

run "fargate_needs_max_containers" {
  command = plan
  variables {
    user_compute         = "fargate"
    container_memory_mib = 2048
  }
  expect_failures = [aws_ecs_task_definition.user]
}

run "ec2_refuses_max_containers" {
  command = plan
  variables {
    max_containers = 50
  }
  expect_failures = [aws_ecs_task_definition.user]
}

run "user_compute_is_ec2_or_fargate" {
  command = plan
  variables {
    user_compute         = "lambda"
    max_containers       = 50
    container_memory_mib = 2048
  }
  expect_failures = [var.user_compute]
}

run "bucket_keeps_no_versions_by_default" {
  assert {
    condition = (
      aws_s3_bucket_versioning.snapshots.versioning_configuration[0].status == "Disabled" &&
      length(aws_s3_bucket_lifecycle_configuration.snapshots) == 0
    )
    error_message = "By default versioning is off and the bucket has no lifecycle configuration."
  }
}

run "no_rule_expires_current_snapshots_by_age" {
  assert {
    condition = alltrue(flatten([
      for c in aws_s3_bucket_lifecycle_configuration.snapshots : [
        for r in c.rule : [for e in r.expiration : (e.days == null || e.days == 0) && e.date == null]
      ]
    ]))
    error_message = "No lifecycle rule expires a current snapshot by age."
  }
}

run "bucket_policy_denies_destroying_snapshots" {
  assert {
    condition     = alltrue([for s in jsondecode(aws_s3_bucket_policy.snapshots.policy).Statement : s.Effect == "Deny"])
    error_message = "The bucket policy has no Allow."
  }
  assert {
    condition = { for s in jsondecode(aws_s3_bucket_policy.snapshots.policy).Statement : s.Sid => jsonencode([s.Principal, s.Action, s.Condition]) } == {
      DenyRouterDestroy = jsonencode(["*", [
        "s3:DeleteObject", "s3:DeleteObjectVersion", "s3:PutObjectRetention", "s3:PutObjectLegalHold", "s3:BypassGovernanceRetention",
        "s3:PutObjectAcl", "s3:PutObjectVersionAcl", "s3:PutObjectTagging", "s3:PutObjectVersionTagging", "s3:GetObjectVersion",
      ], { ArnEquals = { "aws:PrincipalArn" = aws_iam_role.router.arn } }])
      DenyRouterUnconditionalPut = jsonencode(["*", "s3:PutObject", {
        ArnEquals = { "aws:PrincipalArn" = aws_iam_role.router.arn }
        Null      = { "s3:if-none-match" = "true" }
      }])
      DenyLifecyclePurge = jsonencode(["*", [
        "s3:DeleteObjectVersion", "s3:BypassGovernanceRetention", "s3:PutObject", "s3:GetObject", "s3:GetObjectVersion",
        "s3:PutObjectVersionTagging",
      ], { ArnEquals = { "aws:PrincipalArn" = aws_iam_role.lifecycle.arn } }])
      DenyAppBucketConfig = jsonencode(["*", [
        "s3:PutBucketVersioning", "s3:PutLifecycleConfiguration", "s3:PutBucketPolicy", "s3:DeleteBucketPolicy",
        "s3:PutBucketObjectLockConfiguration", "s3:PutBucketAcl", "s3:PutBucketOwnershipControls",
        "s3:PutReplicationConfiguration", "s3:PutBucketPublicAccessBlock", "s3:PutEncryptionConfiguration",
        "s3:PutBucketNotification", "s3:PutIntelligentTieringConfiguration", "s3:DeleteBucket",
      ], { ArnEquals = { "aws:PrincipalArn" = [aws_iam_role.router.arn, aws_iam_role.lifecycle.arn] } }])
    }
    error_message = "The bucket policy denies each listed action to the router's role, the lifecycle task's role or both, and nothing else."
  }
  assert {
    condition = aws_s3_bucket_policy.snapshots.bucket == aws_s3_bucket.snapshots.id && alltrue([
      for s in jsondecode(aws_s3_bucket_policy.snapshots.policy).Statement :
      jsonencode(s.Resource) == jsonencode([aws_s3_bucket.snapshots.arn, "${aws_s3_bucket.snapshots.arn}/*"])
    ])
    error_message = "Every statement covers the snapshot bucket and its objects."
  }
  assert {
    condition     = !contains(flatten([for st in jsondecode(aws_iam_role_policy.lifecycle.policy).Statement : st.Action if st.Effect == "Allow"]), "s3:DeleteObjectVersion")
    error_message = "The lifecycle role may not delete old versions."
  }
}

run "undelete_days_keeps_deleted_snapshots" {
  variables {
    undelete_days = 3
  }
  assert {
    condition = (
      aws_s3_bucket_versioning.snapshots.versioning_configuration[0].status == "Enabled" &&
      length(aws_s3_bucket_lifecycle_configuration.snapshots) == 1 &&
      toset([for r in aws_s3_bucket_lifecycle_configuration.snapshots[0].rule : r.id]) == toset(["noncurrent", "markers"]) &&
      alltrue([for r in aws_s3_bucket_lifecycle_configuration.snapshots[0].rule : r.status == "Enabled"])
    )
    error_message = "With undelete_days, versioning is on with two lifecycle rules."
  }
  assert {
    condition = [
      for r in aws_s3_bucket_lifecycle_configuration.snapshots[0].rule :
      [one(r.noncurrent_version_expiration).noncurrent_days, one(r.abort_incomplete_multipart_upload).days_after_initiation] if r.id == "noncurrent"
    ] == [[3, 1]]
    error_message = "Old versions expire after undelete_days; unfinished uploads are dropped after a day."
  }
  assert {
    condition = [
      for r in aws_s3_bucket_lifecycle_configuration.snapshots[0].rule : one(r.expiration).expired_object_delete_marker if r.id == "markers"
    ] == [true]
    error_message = "Delete markers with no versions left are removed."
  }
}

run "no_rule_expires_current_snapshots_by_age_with_undelete_days" {
  variables {
    undelete_days = 3
  }
  assert {
    condition = alltrue(flatten([
      for c in aws_s3_bucket_lifecycle_configuration.snapshots : [
        for r in c.rule : [for e in r.expiration : (e.days == null || e.days == 0) && e.date == null]
      ]
    ]))
    error_message = "No lifecycle rule expires a current snapshot by age."
  }
}

run "fargate_bucket_policy_denies_destroying_snapshots" {
  variables {
    user_compute         = "fargate"
    max_containers       = 50
    container_memory_mib = 2048
  }
  assert {
    condition = (
      aws_s3_bucket_versioning.snapshots.versioning_configuration[0].status == "Disabled" &&
      length(aws_s3_bucket_lifecycle_configuration.snapshots) == 0
    )
    error_message = "By default versioning is off and the bucket has no lifecycle configuration."
  }
  assert {
    condition = [
      for s in jsondecode(aws_vpc_endpoint.s3.policy).Statement : jsonencode([s.Effect, s.Action, s.Resource, s.Condition])
      if contains(flatten([s.Resource]), aws_s3_bucket.snapshots.arn)
      ] == [
      jsonencode(["Allow", ["s3:ListBucket", "s3:GetObject", "s3:PutObject"], [aws_s3_bucket.snapshots.arn, "${aws_s3_bucket.snapshots.arn}/*"],
      { ArnEquals = { "aws:PrincipalArn" = aws_iam_role.router.arn } }]),
      jsonencode(["Allow", ["s3:ListBucket", "s3:DeleteObject"], [aws_s3_bucket.snapshots.arn, "${aws_s3_bucket.snapshots.arn}/*"],
      { ArnEquals = { "aws:PrincipalArn" = aws_iam_role.lifecycle.arn } }]),
    ]
    error_message = "Only the router's role (list, read, upload) and the lifecycle task's role (list, delete) reach the bucket."
  }
  assert {
    condition = [
      for s in jsondecode(aws_vpc_endpoint.s3.policy).Statement : s.Condition.ArnEquals["aws:PrincipalArn"] if contains(flatten([s.Action]), "s3:DeleteObject")
    ] == [aws_iam_role.lifecycle.arn]
    error_message = "Through the endpoint only the lifecycle task's role may delete."
  }
  assert {
    condition     = alltrue([for s in jsondecode(aws_s3_bucket_policy.snapshots.policy).Statement : s.Effect == "Deny"])
    error_message = "The bucket policy has no Allow."
  }
  assert {
    condition = { for s in jsondecode(aws_s3_bucket_policy.snapshots.policy).Statement : s.Sid => jsonencode([s.Principal, s.Action, s.Condition]) } == {
      DenyRouterDestroy = jsonencode(["*", [
        "s3:DeleteObject", "s3:DeleteObjectVersion", "s3:PutObjectRetention", "s3:PutObjectLegalHold", "s3:BypassGovernanceRetention",
        "s3:PutObjectAcl", "s3:PutObjectVersionAcl", "s3:PutObjectTagging", "s3:PutObjectVersionTagging", "s3:GetObjectVersion",
      ], { ArnEquals = { "aws:PrincipalArn" = aws_iam_role.router.arn } }])
      DenyRouterUnconditionalPut = jsonencode(["*", "s3:PutObject", {
        ArnEquals = { "aws:PrincipalArn" = aws_iam_role.router.arn }
        Null      = { "s3:if-none-match" = "true" }
      }])
      DenyLifecyclePurge = jsonencode(["*", [
        "s3:DeleteObjectVersion", "s3:BypassGovernanceRetention", "s3:PutObject", "s3:GetObject", "s3:GetObjectVersion",
        "s3:PutObjectVersionTagging",
      ], { ArnEquals = { "aws:PrincipalArn" = aws_iam_role.lifecycle.arn } }])
      DenyAppBucketConfig = jsonencode(["*", [
        "s3:PutBucketVersioning", "s3:PutLifecycleConfiguration", "s3:PutBucketPolicy", "s3:DeleteBucketPolicy",
        "s3:PutBucketObjectLockConfiguration", "s3:PutBucketAcl", "s3:PutBucketOwnershipControls",
        "s3:PutReplicationConfiguration", "s3:PutBucketPublicAccessBlock", "s3:PutEncryptionConfiguration",
        "s3:PutBucketNotification", "s3:PutIntelligentTieringConfiguration", "s3:DeleteBucket",
      ], { ArnEquals = { "aws:PrincipalArn" = [aws_iam_role.router.arn, aws_iam_role.lifecycle.arn] } }])
    }
    error_message = "The bucket policy denies each listed action to the router's role, the lifecycle task's role or both, and nothing else."
  }
  assert {
    condition = aws_s3_bucket_policy.snapshots.bucket == aws_s3_bucket.snapshots.id && alltrue([
      for s in jsondecode(aws_s3_bucket_policy.snapshots.policy).Statement :
      jsonencode(s.Resource) == jsonencode([aws_s3_bucket.snapshots.arn, "${aws_s3_bucket.snapshots.arn}/*"])
    ])
    error_message = "Every statement covers the snapshot bucket and its objects."
  }
  assert {
    condition     = !contains(flatten([for st in jsondecode(aws_iam_role_policy.lifecycle.policy).Statement : st.Action if st.Effect == "Allow"]), "s3:DeleteObjectVersion")
    error_message = "The lifecycle role may not delete old versions."
  }
}

run "fargate_undelete_days_keeps_deleted_snapshots" {
  variables {
    user_compute         = "fargate"
    max_containers       = 50
    container_memory_mib = 2048
    undelete_days        = 3
  }
  assert {
    condition = (
      aws_s3_bucket_versioning.snapshots.versioning_configuration[0].status == "Enabled" &&
      length(aws_s3_bucket_lifecycle_configuration.snapshots) == 1 &&
      toset([for r in aws_s3_bucket_lifecycle_configuration.snapshots[0].rule : r.id]) == toset(["noncurrent", "markers"]) &&
      alltrue([for r in aws_s3_bucket_lifecycle_configuration.snapshots[0].rule : r.status == "Enabled"])
    )
    error_message = "With undelete_days, versioning is on with two lifecycle rules."
  }
  assert {
    condition = [
      for r in aws_s3_bucket_lifecycle_configuration.snapshots[0].rule :
      [one(r.noncurrent_version_expiration).noncurrent_days, one(r.abort_incomplete_multipart_upload).days_after_initiation] if r.id == "noncurrent"
    ] == [[3, 1]]
    error_message = "Old versions expire after undelete_days; unfinished uploads are dropped after a day."
  }
  assert {
    condition = [
      for r in aws_s3_bucket_lifecycle_configuration.snapshots[0].rule : one(r.expiration).expired_object_delete_marker if r.id == "markers"
    ] == [true]
    error_message = "Delete markers with no versions left are removed."
  }
  assert {
    condition = alltrue(flatten([
      for c in aws_s3_bucket_lifecycle_configuration.snapshots : [
        for r in c.rule : [for e in r.expiration : (e.days == null || e.days == 0) && e.date == null]
      ]
    ]))
    error_message = "No lifecycle rule expires a current snapshot by age."
  }
}

run "undelete_days_is_at_most_30" {
  command = plan
  variables {
    undelete_days = 31
  }
  expect_failures = [var.undelete_days]
}

run "undelete_days_is_not_negative" {
  command = plan
  variables {
    undelete_days = -1
  }
  expect_failures = [var.undelete_days]
}

run "undelete_days_is_a_whole_number" {
  command = plan
  variables {
    undelete_days = 1.5
  }
  expect_failures = [var.undelete_days]
}

run "sign_up_needs_a_list_or_open_sign_up" {
  command = plan
  variables {
    allowed_emails = []
  }
  expect_failures = [aws_ecs_task_definition.router]
}

run "sign_up_refuses_a_list_with_open_sign_up" {
  command = plan
  variables {
    open_sign_up = true
  }
  expect_failures = [aws_ecs_task_definition.router]
}

run "sign_up_refuses_a_domain_list_with_open_sign_up" {
  command = plan
  variables {
    allowed_emails        = []
    allowed_email_domains = ["example.com"]
    open_sign_up          = true
  }
  expect_failures = [aws_ecs_task_definition.router]
}

run "open_sign_up_alone_is_enough" {
  variables {
    allowed_emails = []
    open_sign_up   = true
  }
  assert {
    condition = { for e in jsondecode(aws_ecs_task_definition.router.container_definitions)[0].environment : e.name => e.value if startswith(e.name, "KNOGGIN_AUTH__") && contains(["ALLOWED_EMAILS", "OPEN_SIGN_UP"], trimprefix(e.name, "KNOGGIN_AUTH__")) } == {
      KNOGGIN_AUTH__ALLOWED_EMAILS = ""
      KNOGGIN_AUTH__OPEN_SIGN_UP   = "true"
    }
    error_message = "Open sign-up reaches the router with an empty list."
  }
}

run "quota_and_sign_up_settings_reach_the_router" {
  variables {
    allowed_emails              = ["a@example.com", "b@example.com"]
    stored_bytes_per_user       = 1048576
    stored_bytes_per_shared_app = 0
    key_max_days                = 30
    max_containers_per_user     = 4
  }
  assert {
    condition = { for e in jsondecode(aws_ecs_task_definition.router.container_definitions)[0].environment : e.name => e.value if contains([
      "KNOGGIN_AUTH__ALLOWED_EMAILS", "KNOGGIN_AUTH__OPEN_SIGN_UP", "KNOGGIN_LIMITS__STORED_BYTES_PER_USER",
      "KNOGGIN_LIMITS__STORED_BYTES_PER_SHARED_APP", "KNOGGIN_LIMITS__KEY_MAX_DAYS", "KNOGGIN_CONTAINERS__MAX_PER_USER",
      ], e.name) } == {
      KNOGGIN_AUTH__ALLOWED_EMAILS                = "a@example.com,b@example.com"
      KNOGGIN_AUTH__OPEN_SIGN_UP                  = "false"
      KNOGGIN_LIMITS__STORED_BYTES_PER_USER       = "1048576"
      KNOGGIN_LIMITS__STORED_BYTES_PER_SHARED_APP = "0"
      KNOGGIN_LIMITS__KEY_MAX_DAYS                = "30"
      KNOGGIN_CONTAINERS__MAX_PER_USER            = "4"
    }
    error_message = "The sign-up list and the quota variables are the router's environment."
  }
}

run "quota_defaults" {
  assert {
    condition = { for e in jsondecode(aws_ecs_task_definition.router.container_definitions)[0].environment : e.name => e.value if contains([
      "KNOGGIN_LIMITS__STORED_BYTES_PER_USER", "KNOGGIN_LIMITS__STORED_BYTES_PER_SHARED_APP",
      "KNOGGIN_LIMITS__KEY_MAX_DAYS", "KNOGGIN_CONTAINERS__MAX_PER_USER",
      ], e.name) } == {
      KNOGGIN_LIMITS__STORED_BYTES_PER_USER       = "268435456"
      KNOGGIN_LIMITS__STORED_BYTES_PER_SHARED_APP = "268435456"
      KNOGGIN_LIMITS__KEY_MAX_DAYS                = "365"
      KNOGGIN_CONTAINERS__MAX_PER_USER            = "6"
    }
    error_message = "Defaults: 256 MiB each, 365 days, 6 containers per user."
  }
}

run "max_containers_per_user_refuses_1" {
  command = plan
  variables {
    max_containers_per_user = 1
  }
  expect_failures = [var.max_containers_per_user]
}

run "max_containers_per_user_allows_0" {
  command = plan
  variables {
    max_containers_per_user = 0
  }
}

run "max_containers_per_user_allows_2" {
  command = plan
  variables {
    max_containers_per_user = 2
  }
}

run "max_containers_per_user_is_a_whole_number" {
  command = plan
  variables {
    max_containers_per_user = 2.5
  }
  expect_failures = [var.max_containers_per_user]
}

run "stored_bytes_refuse_less_than_1_mib" {
  command = plan
  variables {
    stored_bytes_per_user       = 1000
    stored_bytes_per_shared_app = 1
  }
  expect_failures = [var.stored_bytes_per_user, var.stored_bytes_per_shared_app]
}

run "key_max_days_is_1_to_3650" {
  command = plan
  variables {
    key_max_days = 3651
  }
  expect_failures = [var.key_max_days]
}

run "key_max_days_is_not_0" {
  command = plan
  variables {
    key_max_days = 0
  }
  expect_failures = [var.key_max_days]
}

run "workos_secret_on" {
  variables {
    workos_api_key_secret_arn = "arn:aws:secretsmanager:eu-west-1:111122223333:secret:workos"
  }
  assert {
    condition     = contains(aws_route53_resolver_firewall_domain_list.allow.domains, "api.workos.com")
    error_message = "With the WorkOS key on, the allow list holds api.workos.com."
  }
  assert {
    condition     = { for e in jsondecode(aws_ecs_task_definition.router.container_definitions)[0].secrets : e.name => e.valueFrom }["KNOGGIN_AUTH__WORKOS_API_KEY"] == "arn:aws:secretsmanager:eu-west-1:111122223333:secret:workos"
    error_message = "With the WorkOS key on, the router task gets it from Secrets Manager."
  }
  assert {
    condition = contains(flatten([
      for s in jsondecode(aws_iam_role_policy.router_execution.policy).Statement : s.Resource if s.Sid == "Secrets"
    ]), "arn:aws:secretsmanager:eu-west-1:111122223333:secret:workos")
    error_message = "The router's execution role may read the WorkOS key."
  }
}

run "workos_secret_off" {
  assert {
    condition     = !contains(aws_route53_resolver_firewall_domain_list.allow.domains, "api.workos.com")
    error_message = "With the WorkOS key off, api.workos.com is not allowed."
  }
  assert {
    condition     = !contains([for e in jsondecode(aws_ecs_task_definition.router.container_definitions)[0].secrets : e.name], "KNOGGIN_AUTH__WORKOS_API_KEY")
    error_message = "With the WorkOS key off, the router task has no such secret."
  }
}
