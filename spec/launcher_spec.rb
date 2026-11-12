# frozen_string_literal: true

RSpec.describe "the lazy-rspec launcher" do
  # The supervisor is built by cargo, not by this suite.
  binary = %w[release debug].map { |profile| File.join(REPO_ROOT, "target", profile, "lazy-rspec") }
                            .select { |path| File.executable?(path) }
                            .max_by { |path| File.mtime(path) }

  let(:app) do
    project(
      "lib/thing.rb" => "module Thing; VALUE = 1; end\n",
      "spec/spec_helper.rb" => "$LOAD_PATH.unshift File.expand_path('../lib', __dir__)\n",
      "spec/thing_spec.rb" => <<~RUBY
        require "spec_helper"
        require "thing"
        RSpec.describe(Thing) { it("is one") { expect(Thing::VALUE).to eq(1) } }
      RUBY
    )
  end

  # A copy of the gem's Ruby files in a directory whose name has a space.
  def gem_copy
    dir = File.join(project({}), "gem home")
    FileUtils.mkdir_p(dir)
    FileUtils.cp_r([File.join(REPO_ROOT, "lib"), File.join(REPO_ROOT, "exe")], dir)
    dir
  end

  def launch(gem_dir, app_dir, env, *args)
    clean = { "SPEC_OPTS" => nil, "RUBYOPT" => nil, "LAZY_RSPEC_RUNNER" => nil, "LAZY_RSPEC_RUNNER_ARGV" => nil,
              "LAZY_RSPEC_BIN" => nil }
    out, status = Open3.capture2e(clean.merge(env), RbConfig.ruby, File.join(gem_dir, "exe/lazy-rspec"), *args,
                                  chdir: app_dir)
    [out, status.exitstatus]
  end

  it "runs the suite and then replays it from cache", skip: (binary ? false : "supervisor binary not built") do
    first, status = launch(REPO_ROOT, app, { "LAZY_RSPEC_BIN" => binary }, "run", "--", "--no-color")
    expect(first).to include("1 example, 0 failures").and include("0 unchanged and replayed from cache, 1 run")
    expect(status).to eq(0)

    second, = launch(REPO_ROOT, app, { "LAZY_RSPEC_BIN" => binary }, "run", "--", "--no-color")
    expect(second).to include("1 example, 0 failures").and include("1 unchanged and replayed from cache, 0 run")
  end

  it "works when the gem is installed under a path with spaces",
     skip: (binary ? false : "supervisor binary not built") do
    out, status = launch(gem_copy, app, { "LAZY_RSPEC_BIN" => binary }, "run", "--", "--no-color")
    expect(out).to include("1 example, 0 failures").and include("1 run")
    expect(status).to eq(0)
  end

  it "explains how to get the supervisor binary when it is missing" do
    out, status = launch(gem_copy, app, {}, "run")
    expect(out).to include("the supervisor binary is missing").and include("libexec/lazy-rspec")
    expect(status).to eq(1)
  end
end
