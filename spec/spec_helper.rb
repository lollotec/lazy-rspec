# frozen_string_literal: true

require "fileutils"
require "open3"
require "rbconfig"
require "tmpdir"

REPO_ROOT = File.expand_path("..", __dir__)

module ProjectHelpers
  RUNNER = [RbConfig.ruby, "-I#{File.join(REPO_ROOT, 'lib')}", File.join(REPO_ROOT, "exe/lazy-rspec-runner")].freeze
  PLAIN = [RbConfig.ruby, Gem.bin_path("rspec-core", "rspec")].freeze

  # Creates a throwaway project from a hash of path => contents.
  def project(files)
    dir = File.realpath(Dir.mktmpdir("lazy-rspec-"))
    @project_dirs << dir
    files.each do |path, contents|
      full = File.join(dir, path)
      FileUtils.mkdir_p(File.dirname(full))
      File.write(full, contents)
    end
    dir
  end

  def run_in(dir, command, *args, env: {})
    # Keep the outer RSpec run's settings from leaking into the inner one.
    clean = { "SPEC_OPTS" => nil, "RUBYOPT" => nil }
    out, status = Open3.capture2e(clean.merge(env), *command, "--no-color", *args, chdir: dir)
    [out, status.exitstatus]
  end

  def lazy(dir, *args, **opts)
    run_in(dir, RUNNER, *args, **opts)
  end

  def plain(dir, *args, **opts)
    run_in(dir, PLAIN, *args, **opts)
  end

  # Timings differ between any two runs.
  def normalize(output)
    output.gsub(/\d+(\.\d+)?(e-?\d+)? seconds?/, "N seconds")
          .gsub(/"(run_time|duration)":[\d.e-]+/, '"\1":N')
  end
end

RSpec.configure do |config|
  config.include ProjectHelpers
  config.before { @project_dirs = [] }
  config.after { @project_dirs.each { |dir| FileUtils.remove_entry(dir) } }
end

$LOAD_PATH.unshift File.join(REPO_ROOT, "lib")
