# frozen_string_literal: true

require_relative "lib/lazy_rspec"

# Set LAZY_RSPEC_PRECOMPILED=1 to package the binary already built at
# libexec/lazy-rspec into a platform gem that needs no Rust toolchain.
precompiled = ENV["LAZY_RSPEC_PRECOMPILED"] == "1"

Gem::Specification.new do |spec|
  spec.name = "lazy_rspec"
  spec.version = LazyRspec::VERSION
  spec.summary = "Run only the RSpec files whose traced inputs changed"
  spec.description = "Traces the files each spec file reads, hashes them, and skips spec files " \
                     "whose inputs are unchanged, replaying their cached results. Linux only."
  spec.authors = ["lazy-rspec contributors"]
  spec.license = "MIT"
  spec.homepage = "https://github.com/lollotec/lazy-rspec"
  spec.metadata = {
    "source_code_uri" => spec.homepage,
    "bug_tracker_uri" => "#{spec.homepage}/issues",
    "changelog_uri" => "#{spec.homepage}/blob/main/CHANGELOG.md",
    "rubygems_mfa_required" => "true"
  }
  # Ruby 3.2 and older schedule threads with signals, which can make a traced
  # file call fail. See "Signals" in DESIGN.md.
  spec.required_ruby_version = ">= 3.3"

  spec.files = Dir["lib/**/*.rb", "exe/*", "README.md", "DESIGN.md", "LICENSE", "CHANGELOG.md"]
  spec.bindir = "exe"
  spec.executables = %w[lazy-rspec lazy-rspec-runner]
  spec.require_paths = ["lib"]

  if precompiled
    spec.platform = Gem::Platform.new("#{Gem::Platform.local.cpu}-linux")
    spec.files += ["libexec/lazy-rspec"]
  else
    spec.files += Dir["src/**/*.rs", "Cargo.toml", "Cargo.lock", "ext/**/*.rb"]
    spec.extensions = ["ext/lazy_rspec/extconf.rb"]
  end

  spec.add_dependency "rspec-core", "~> 3.10"
end
