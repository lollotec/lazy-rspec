# frozen_string_literal: true

# Builds the lazy-rspec supervisor, a standalone Rust binary, when the gem is
# installed from source. RubyGems expects an extension build to leave a
# Makefile behind, so an empty one is written at the end.

require "fileutils"
require "rbconfig"

root = File.expand_path("../..", __dir__)
target = File.join(root, "libexec/lazy-rspec")

unless RbConfig::CONFIG["host_os"].include?("linux")
  abort "lazy_rspec supports Linux only: it relies on seccomp user notifications."
end

unless File.executable?(target)
  cargo = ENV.fetch("CARGO", "cargo")
  unless system(cargo, "--version", out: File::NULL, err: File::NULL)
    abort "lazy_rspec needs a Rust toolchain to build its supervisor binary, and `#{cargo}` was not " \
          "found. Install Rust from https://rustup.rs, or use a precompiled gem for your platform."
  end
  build_dir = File.join(root, "target")
  command = [cargo, "build", "--release", "--locked", "--manifest-path", File.join(root, "Cargo.toml"),
             "--target-dir", build_dir]
  system(*command) or abort "lazy_rspec: `#{command.join(' ')}` failed"
  FileUtils.mkdir_p(File.dirname(target))
  FileUtils.install(File.join(build_dir, "release/lazy-rspec"), target, mode: 0o755)
  # The build tree is large and no longer needed.
  FileUtils.rm_rf(build_dir)
end

File.write("Makefile", "all:\n\ninstall:\n\nclean:\n")
