# MongoDB with AWS IAM

DBDelve can log in to MongoDB Atlas, or any deployment that accepts the
`MONGODB-AWS` mechanism, with AWS credentials in place of a database user and
password. The AWS SDK resolves the credentials; DBDelve stores none of them in
its own files, only the name of the AWS profile and region you pick. The SDK
keeps its own IAM Identity Center cache under `~/.aws/sso/cache` up to date,
as the AWS CLI does.

## Connecting

Pick **MongoDB**, fill in the host (turn **SRV host** on for an Atlas
`mongodb+srv` name), and set **Authentication** to **AWS IAM (MONGODB-AWS)**.
User and Password give way to two optional fields:

- **AWS profile.** A profile from your AWS config or credentials file. The
  button beside the field lists the ones those files name, narrowed to what
  you have typed; a name they do not list can be typed in. Blank is the
  **default credential chain**: environment variables, then the profile
  `AWS_PROFILE` names or `default`, then a web identity token, then a container
  or instance role.
- **AWS region.** Where a role is assumed, for example `eu-west-3`. Blank is
  the region the AWS SDK finds: `AWS_REGION`, then `AWS_DEFAULT_REGION`, then
  the profile's `region`, then an instance's own.

Pasting a URL selects the mechanism for you:

```text
mongodb+srv://cluster.example.mongodb.net/?authSource=%24external&authMechanism=MONGODB-AWS
```

The picker and the Options field are one setting: the picker writes
`authMechanism=MONGODB-AWS&authSource=%24external` into Options and reads it
back from there. Every other option stays as typed.

Each connection resolves its own profile, so two connections on two AWS
profiles work side by side, and nothing needs exporting before DBDelve starts.
A named profile is used on its own: if it fails, DBDelve says so and never
falls back to another identity. The cluster needs a database user for the IAM
role or user the credentials belong to.

## Profiles that work

Anything the AWS SDK resolves from a profile:

```ini
# IAM Identity Center (SSO). Sign in first: aws sso login --profile dev
[profile dev]
sso_session = company
sso_account_id = 123456789012
sso_role_name = DeveloperAccess

[sso-session company]
sso_start_url = https://example.awsapps.com/start
sso_region = eu-west-1

# A role assumed from another profile. Needs a region, here or in the form.
[profile mongodb]
role_arn = arn:aws:iam::123456789012:role/MongoDBAccess
source_profile = dev
region = eu-west-3

# Credentials printed by a command.
[profile external]
credential_process = /usr/local/bin/my-credential-helper --role MongoDBAccess
```

Static access keys and session tokens in the credentials file work too.
`AWS_CONFIG_FILE` and `AWS_SHARED_CREDENTIALS_FILE` move the two files, as
they do for the AWS CLI. Neither the AWS CLI nor any helper needs to be
installed for profiles that do not call one.

## Temporary credentials

Credentials are resolved when the connection opens and again whenever MongoDB
opens another socket after they have neared their expiry, so a session outlives
the credentials it started with. Until then they are reused, so a
`credential_process` runs once rather than once per socket. Credentials that
say nothing about when they expire are reused for five minutes. DBDelve never starts
an interactive sign-in: when an Identity Center session has expired, the next
login fails and says to sign in again.

An AWS IAM login is made only over TLS, since it sends a session token and a
signed request to the server: with Encryption off it is refused, and Prefer
does not fall back to a plain connection. Choosing AWS IAM moves Encryption
from its default to Verify full, so the server's certificate is checked too,
and choosing Default again puts it back; a pasted URL that asks for AWS IAM
and sets no TLS option means Verify full as well. Prefer and Require do not
check the certificate, and stay available if you pick them.

DBDelve stores no AWS secret. A connection URL that carries access keys, or
Options that carry a session token (`authMechanismProperties=AWS_SESSION_TOKEN:…`),
are refused: put the credentials in an AWS profile and name it instead.

## Troubleshooting

- **The profile was not found.** The name is not in the AWS config or
  credentials file DBDelve reads. Check `AWS_CONFIG_FILE`, and that the app was
  started from an environment that has it.
- **No current IAM Identity Center session.** Run `aws sso login --profile
  <profile>` and reconnect.
- **The credential_process command failed.** Run the command from the AWS
  config file in a terminal to see its error. An app started from the Dock or a
  launcher has a shorter `PATH` than a shell, so give the command its full
  path.
- **No AWS region is set.** Fill in AWS region, or add `region` to the profile.
- **AWS refused to give credentials.** The source profile may not assume the
  role: check the role's trust policy.
- **The server refused the identity.** The credentials resolved, but the
  deployment has no database user for that IAM role or user. In Atlas, add one
  under Database Access with the AWS IAM authentication method, using the
  role's ARN.

Through an SSH tunnel or a proxy the usual MongoDB limits apply: no SRV name,
no seed list, and no Verify CA or Verify full, since the certificate cannot be
checked against the address that is dialled. Set Encryption to Require there:
the login is encrypted, and the server's certificate is not checked. The AWS
SDK's own requests to AWS do not go through either.
