# frozen_string_literal: true

# What the release workflow needs from GitHub, put there from this machine.
#
# The signing certificate and the notary key live in 1Password
# and nowhere else, in a single item whose fields are named after the secrets
# themselves; `task ci:secrets` reads them with the `op` CLI and writes them
# into the repository's `production` environment with `gh`. GitHub never holds
# a 1Password credential, and the workflow reads plain environment secrets.
#
# Both tools authenticate as you: `op signin` and `gh auth login` first.

require "base64"
require "json"
require "tmpdir"
require "securerandom"
require "shellwords"

# An empty variable counts as unset: the Taskfile passes every one of these.
def ci_setting(name, default)
  value = ENV[name].to_s
  value.empty? ? default : value
end

CI_REPOSITORY = ci_setting("GH_REPOSITORY", "exlee/inboxctl")
CI_ENVIRONMENT = ci_setting("GH_ENVIRONMENT", "production")
CI_VAULT = ci_setting("OP_VAULT", "Inboxctl")

# The one item in CI_VAULT that holds every secret below.
CI_ITEM = ci_setting("OP_ITEM", "CI Secrets")

# Every secret the release workflow maps, and how its field is read. The
# field label is the secret name, so a secret lives at
# `op://<vault>/<item>/<SECRET_NAME>`. A `:file` field is an attachment,
# named after the secret too, that the workflow receives base64-encoded;
# `:text` is copied as it is.
#
# `task ci:secrets` reports which fields are still missing from the item.
CI_SECRETS = {
  # A Developer ID Application certificate and its private key, exported
  # together from Keychain Access as a .p12, plus the password chosen then.
  "APPLE_CERTIFICATE_P12_BASE64" => :file,
  "APPLE_CERTIFICATE_PASSWORD" => :text,
  # An App Store Connect team API key: the .p8 Apple offers once, its key
  # ID, and the issuer UUID from Users and Access > Integrations.
  "APPLE_NOTARY_KEY_P8_BASE64" => :file,
  "APPLE_NOTARY_KEY_ID" => :text,
  "APPLE_NOTARY_ISSUER_ID" => :text,
}.freeze

# The throwaway keychain CI imports the certificate into needs a password;
# it is minted fresh on every sync and kept nowhere.
CI_GENERATED_SECRETS = %w[APPLE_KEYCHAIN_PASSWORD].freeze

def ci_run(*command, input: nil)
  output = IO.popen(command, "r+", err: [:child, :out]) do |io|
    if input
      io.write(input)
      io.close_write
    end
    io.read
  end
  [$?.success?, output]
end

# `op` asks the desktop app for authorization on its first call, so it is
# only checked by the task that reads the vault.
def ci_require_tools(*tools)
  tools.each do |tool|
    abort "#{tool} is not installed (`brew install #{tool == "op" ? "1password-cli" : "gh"}`)" if `command -v #{tool}`.strip.empty?
  end
  if tools.include?("gh")
    ok, output = ci_run("gh", "auth", "status")
    abort "gh is not signed in:\n#{output}" unless ok
  end
  if tools.include?("op")
    ok, output = ci_run("op", "vault", "get", CI_VAULT, "--format", "json")
    abort "op cannot open the #{CI_VAULT} vault (`op signin`?):\n#{output}" unless ok
  end
end

# The fields CI_ITEM holds, by label, or nil when the item does not exist.
# Values are not fetched here; `op read` does that one at a time, so a
# missing field is reported before anything is sent.
def ci_item_fields
  ok, output = ci_run("op", "item", "get", CI_ITEM, "--vault", CI_VAULT, "--format", "json")
  return nil unless ok
  item = JSON.parse(output)
  labels = (item["fields"] || []).map { |field| field["label"] }
  labels += (item["files"] || []).map { |file| file["name"] }
  labels.compact
end

# What the item still owes, as reader-facing lines, given the labels it
# carries (nil when the item itself is absent). Empty means it is ready.
def ci_missing_secrets(labels, secrets: CI_SECRETS, item: CI_ITEM)
  return ["  item #{item.inspect} is missing"] if labels.nil?
  secrets.reject { |name, _kind| labels.include?(name) }
         .map { |name, kind| "  #{name}: no #{kind} field #{name.inspect} on #{item.inspect}" }
end

# Reads one field. Text comes back on stdout, without the newline `op`
# appends to it. A file does not: stdout is a text channel, and it trims
# the last byte of a p12 or a p8 that ends in a newline, which
# `security import` reports much later as "Unable to decode the provided
# data". `--out-file` hands the attachment to the filesystem instead, and
# it is read back in binary.
def ci_read_field(name, kind)
  reference = ci_reference(name)
  return ci_read_text(reference) unless kind == :file
  Dir.mktmpdir("ci-secret") do |directory|
    destination = File.join(directory, name)
    ok, output = ci_run("op", "read", "--out-file", destination, reference)
    abort "could not read #{reference}:\n#{output}" unless ok
    Base64.strict_encode64(ci_file_bytes(name, File.binread(destination)))
  end
end

def ci_read_text(reference)
  ok, output = ci_run("op", "read", "--no-newline", reference)
  abort "could not read #{reference}:\n#{output}" unless ok
  output
end

# What each file field must look like. A .p12 is DER: a SEQUENCE, long
# form, two length bytes. A .p8 from App Store Connect is PEM.
CI_FILE_SHAPES = {
  "APPLE_CERTIFICATE_P12_BASE64" => [/\A\x30\x82/n, "a DER PKCS#12, as exported from Keychain Access"],
  "APPLE_NOTARY_KEY_P8_BASE64" => [/\A-----BEGIN PRIVATE KEY-----/n, "a PEM private key, the AuthKey_*.p8 from App Store Connect"],
}.freeze

# The bytes to send for a file field, from what the attachment holds.
#
# The attachment is meant to be the file itself, and the `_BASE64` in the
# name describes the GitHub secret, not the vault. Someone reading it the
# other way and running the file through `base64` first gets an attachment
# that is already text, and encoding it a second time here would hand the
# signing job base64 where it wants a p12 -- "Unable to decode the
# provided data", an hour and two jobs later. So an attachment that fails
# its shape is decoded once and offered again; it is taken only if that
# yields the shape, which is why raw bytes are never mistaken for text.
#
# An attachment that is empty, or is not the thing its name claims either
# way round, stops the task here, twenty minutes before the signing job
# would.
def ci_file_bytes(name, bytes)
  abort "#{ci_reference(name)} is empty" if bytes.empty?
  shape, want = CI_FILE_SHAPES[name]
  return bytes if shape.nil? || bytes.match?(shape)
  decoded = ci_base64_decode(bytes)
  return decoded if decoded&.match?(shape)
  abort "#{ci_reference(name)} is not #{want} " \
        "(#{bytes.bytesize} bytes starting #{bytes.byteslice(0, 8).unpack1("H*")})"
end

def ci_base64_decode(bytes)
  Base64.strict_decode64(bytes.gsub(/\s/n, ""))
rescue ArgumentError
  nil
end

def ci_reference(name)
  "op://#{CI_VAULT}/#{CI_ITEM}/#{name}"
end

def ci_ensure_environment
  ok, output = ci_run("gh", "api", "--method", "PUT", "repos/#{CI_REPOSITORY}/environments/#{CI_ENVIRONMENT}")
  abort "could not create the #{CI_ENVIRONMENT} environment:\n#{output}" unless ok
  puts "  environment #{CI_ENVIRONMENT} exists"
end

# `gh secret set` takes the value on stdin, and only when `--body` is
# absent: `--body -` is not a stdin marker, it sets the secret to a single
# dash. That reaches CI as a value the workflow's `-n` check accepts and
# `base64 -D` turns into an empty file, which `security import` reports as
# "Unable to decode the provided data", naming neither the secret nor the
# dash. So the value never goes in the argument list.
def ci_secret_command(name)
  ["gh", "secret", "set", name, "--repo", CI_REPOSITORY, "--env", CI_ENVIRONMENT]
end

def ci_set_secret(name, value)
  ok, output = ci_run(*ci_secret_command(name), input: value)
  abort "could not set #{name}:\n#{output}" unless ok
end

def ci_setup
  ci_require_tools("gh")
  puts "configuring #{CI_REPOSITORY}..."
  ci_ensure_environment
end

def ci_sync_secrets(dry_run:)
  ci_require_tools("op", "gh")

  # Every field is checked before the first write, so an item missing one
  # leaves GitHub holding either the previous full set or the new one,
  # never half of each.
  puts "checking #{CI_ITEM.inspect} in the #{CI_VAULT} vault..."
  missing = ci_missing_secrets(ci_item_fields)
  abort "the #{CI_VAULT} vault is not ready:\n#{missing.join("\n")}" unless missing.empty?
  puts "  every field is present"

  if dry_run
    puts "DRY_RUN=1, would set #{(CI_SECRETS.keys + CI_GENERATED_SECRETS).join(", ")} on #{CI_REPOSITORY} (#{CI_ENVIRONMENT})"
    return
  end

  ci_ensure_environment
  CI_SECRETS.each do |name, kind|
    print "  #{name} <- #{ci_reference(name)}..."
    ci_set_secret(name, ci_read_field(name, kind))
    puts " set"
  end
  CI_GENERATED_SECRETS.each do |name|
    print "  #{name} <- generated..."
    ci_set_secret(name, SecureRandom.base64(32))
    puts " set"
  end
  puts "done: #{CI_SECRETS.size + CI_GENERATED_SECRETS.size} secrets on #{CI_REPOSITORY} (#{CI_ENVIRONMENT})"
end

if $PROGRAM_NAME == __FILE__
  case ARGV
  when ["setup"] then ci_setup
  when ["secrets"] then ci_sync_secrets(dry_run: ENV["DRY_RUN"] == "1")
  else abort "usage: ruby dev/ci_secrets.rb (setup | secrets)"
  end
end
