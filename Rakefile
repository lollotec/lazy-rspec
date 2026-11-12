# frozen_string_literal: true

require "fileutils"

BINARY = "target/release/lazy-rspec"

desc "Build the supervisor binary"
task :build do
  sh "cargo build --release --locked"
end

desc "Run every test suite"
task test: :build do
  sh "cargo test"
  sh "bundle exec rspec"
end

namespace :gem do
  desc "Build the source gem, which compiles the binary on install"
  task :source do
    FileUtils.mkdir_p("pkg")
    sh "gem build lazy_rspec.gemspec --output pkg/lazy_rspec.gem"
  end

  desc "Build a precompiled gem for this machine's architecture"
  task native: :build do
    FileUtils.mkdir_p(%w[pkg libexec])
    FileUtils.install(BINARY, "libexec/lazy-rspec", mode: 0o755)
    begin
      sh({ "LAZY_RSPEC_PRECOMPILED" => "1" }, "gem build lazy_rspec.gemspec --output pkg/lazy_rspec-native.gem")
    ensure
      FileUtils.rm_rf("libexec")
    end
  end
end

task default: :test
