# frozen_string_literal: true

require_relative "lib/lazy_rspec"

Gem::Specification.new do |spec|
  spec.name = "lazy_rspec"
  spec.version = LazyRspec::VERSION
  spec.summary = "Run only the RSpec files whose traced inputs changed"
  spec.authors = ["lazy-rspec contributors"]
  spec.license = "MIT"
  spec.required_ruby_version = ">= 3.1"

  spec.files = Dir["lib/**/*.rb", "exe/*", "README.md", "DESIGN.md"]
  spec.bindir = "exe"
  spec.executables = ["lazy-rspec-runner"]
  spec.require_paths = ["lib"]

  spec.add_dependency "rspec-core", "~> 3.10"
end
