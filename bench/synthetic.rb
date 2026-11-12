#!/usr/bin/env ruby
# frozen_string_literal: true

# Generates a plain-Ruby project and times it under rspec and lazy-rspec.
#
#   cargo build --release
#   ruby bench/synthetic.rb [SPEC_FILES] [MS_PER_SPEC_FILE]
#
# Each spec file requires a shared base library and three of its own, and has
# four examples that together sleep for MS_PER_SPEC_FILE milliseconds,
# standing in for real work.

require "benchmark"
require "fileutils"
require "rbconfig"
require "tmpdir"

REPO = File.expand_path("..", __dir__)
BIN = File.join(REPO, "target/release/lazy-rspec")
RUNNER = [RbConfig.ruby, "-I#{File.join(REPO, 'lib')}", File.join(REPO, "exe/lazy-rspec-runner")].freeze
abort "build the release binary first: cargo build --release" unless File.executable?(BIN)

specs = (ARGV[0] || 200).to_i
ms = (ARGV[1] || 20).to_f
dir = File.realpath(Dir.mktmpdir("lazy-rspec-bench-"))
at_exit { FileUtils.remove_entry(dir) }

FileUtils.mkdir_p(%w[lib spec].map { |d| File.join(dir, d) })
File.write(File.join(dir, "spec/spec_helper.rb"), <<~RUBY)
  $LOAD_PATH.unshift File.expand_path("../lib", __dir__)
RUBY
File.write(File.join(dir, "lib/base.rb"), "module Base; VALUE = 1; end\n")
specs.times do |n|
  3.times do |k|
    File.write(File.join(dir, "lib/unit_#{n}_#{k}.rb"), <<~RUBY)
      require "base"
      module Unit#{n}x#{k}; VALUE = Base::VALUE + #{k}; end
    RUBY
  end
  File.write(File.join(dir, "spec/unit_#{n}_spec.rb"), <<~RUBY)
    require "spec_helper"
    #{3.times.map { |k| %(require "unit_#{n}_#{k}") }.join("\n")}
    RSpec.describe "unit #{n}" do
      4.times do |i|
        it("works \#{i}") { sleep #{ms / 4000.0}; expect(Unit#{n}x0::VALUE).to eq(1) }
      end
    end
  RUBY
end

def timed(dir, label, *command)
  out = nil
  seconds = Benchmark.realtime do
    out = IO.popen([{ "SPEC_OPTS" => nil }, *command, chdir: dir, err: %i[child out]], &:read)
  end
  abort "#{label} failed:\n#{out}" unless $?.success?
  summary = out[/\d+ spec files?: .*/]
  puts format("%-44s %6.2f s   %s", label, seconds, summary)
end

lazy = [BIN, "run", "--runner", RUNNER.join(" "), "--"]
puts "#{specs} spec files, #{ms.round} ms of simulated work each (#{(specs * ms / 1000).round(1)} s in total)"
puts
timed(dir, "rspec", RbConfig.ruby, Gem.bin_path("rspec-core", "rspec"))
timed(dir, "fork server alone, no tracing", *RUNNER)
timed(dir, "lazy-rspec run, empty cache", *lazy)
timed(dir, "lazy-rspec run, nothing changed", *lazy)
File.write(File.join(dir, "lib/unit_0_1.rb"), "require \"base\"\nmodule Unit0x1; VALUE = 5; end\n")
timed(dir, "lazy-rspec run, one library edited", *lazy)
File.write(File.join(dir, "spec/unit_1_spec.rb"), File.read(File.join(dir, "spec/unit_1_spec.rb")) + "# edited\n")
timed(dir, "lazy-rspec run, one spec file edited", *lazy)
File.write(File.join(dir, "lib/base.rb"), "module Base; VALUE = 1; end\n# edited\n")
timed(dir, "lazy-rspec run, shared library edited", *lazy)
