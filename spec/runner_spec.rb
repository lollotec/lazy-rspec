# frozen_string_literal: true

RSpec.describe "lazy-rspec-runner" do
  let(:mixed_project) do
    project(
      "lib/calc.rb" => "class Calc; def add(a, b) = a + b; end\n",
      "spec/spec_helper.rb" => <<~RUBY,
        $LOAD_PATH.unshift File.expand_path("../lib", __dir__)
      RUBY
      "spec/calc_spec.rb" => <<~RUBY,
        require "spec_helper"
        require "calc"
        RSpec.describe Calc do
          describe "#add" do
            it("adds") { expect(Calc.new.add(1, 2)).to eq(3) }
            it("fails") { expect(Calc.new.add(1, 2)).to eq(4) }
            it { expect(1).to eq(1) }
            it("raises") { raise ArgumentError, "boom" }
            it("aggregates", :aggregate_failures) { expect(1).to eq(2); expect(3).to eq(4) }
          end
          it("is pending") { pending "later"; expect(1).to eq(2) }
          xit("is skipped") { }
          it("was fixed") { pending "old"; expect(1).to eq(1) }
        end
      RUBY
      "spec/other_spec.rb" => <<~RUBY
        require "spec_helper"
        RSpec.shared_examples "thing" do
          it("shared fails") { expect(:a).to eq(:b) }
        end
        RSpec.describe "Other" do
          include_examples "thing"
          it("passes") { expect(1).to eq(1) }
        end
      RUBY
    )
  end

  %w[progress documentation json].each do |formatter|
    it "prints what rspec prints with the #{formatter} formatter" do
      args = ["--format", formatter, "--order", "defined"]
      expected, expected_status = plain(mixed_project, *args)
      actual, status = lazy(mixed_project, *args)

      expect(normalize(actual)).to eq(normalize(expected))
      expect(status).to eq(expected_status)
      expect(actual).to include("10 examples, 5 failures, 2 pending")
    end
  end

  it "exits 0 when everything passes" do
    dir = project("spec/ok_spec.rb" => 'RSpec.describe("ok") { it("works") { } }')
    out, status = lazy(dir)
    expect(out).to include("1 example, 0 failures")
    expect(status).to eq(0)
  end

  it "honours line-number filters" do
    out, status = lazy(mixed_project, "spec/calc_spec.rb:5")
    expect(out).to include("1 example, 0 failures")
    expect(status).to eq(0)
  end

  it "reports the random seed and orders files by it" do
    first, = lazy(mixed_project, "--order", "rand:42")
    second, = lazy(mixed_project, "--order", "rand:42")
    expect(first).to include("Randomized with seed 42")
    expect(normalize(first)).to eq(normalize(second))
  end

  it "stops after the first failure with --fail-fast" do
    out, = lazy(mixed_project, "--fail-fast", "--order", "defined")
    expect(out).to match(/, 1 failure/)
    expect(out).not_to include("Other")
  end

  it "runs each spec file in its own process, booting the helper once" do
    dir = project(
      "spec/spec_helper.rb" => <<~RUBY,
        puts "helper loaded in \#{Process.pid}"
        RSpec.configure do |c|
          c.before(:suite) { puts "suite hook in \#{Process.pid}" }
        end
      RUBY
      "spec/a_spec.rb" => <<~RUBY,
        require "spec_helper"
        LEAK = 1
        RSpec.describe("a") { it("x") { puts "example a in \#{Process.pid}" } }
      RUBY
      "spec/b_spec.rb" => <<~RUBY
        require "spec_helper"
        RSpec.describe("b") do
          it("y") { puts "example b in \#{Process.pid}"; expect(defined?(LEAK)).to be_nil }
        end
      RUBY
    )
    out, status = lazy(dir, "--order", "defined")
    expect(status).to eq(0), out

    helper = out.scan(/helper loaded in (\d+)/).flatten
    suite = out.scan(/suite hook in (\d+)/).flatten
    examples = out.scan(/example \w in (\d+)/).flatten
    expect(helper.size).to eq(1)
    expect(suite).to eq(helper)
    expect(examples.size).to eq(2)
    expect((examples + helper).uniq.size).to eq(3)
  end

  it "preloads the helpers named in LAZY_RSPEC_PRELOAD" do
    dir = project(
      "spec/custom_helper.rb" => 'puts "custom helper loaded"',
      "spec/a_spec.rb" => 'RSpec.describe("a") { it("x") { } }',
      "spec/b_spec.rb" => 'RSpec.describe("b") { it("y") { } }'
    )
    out, = lazy(dir, env: { "LAZY_RSPEC_PRELOAD" => "custom_helper" })
    expect(out.scan("custom helper loaded").size).to eq(1)
  end

  it "keeps going after a file fails to load, and exits non-zero" do
    dir = project(
      "spec/a_broken_spec.rb" => 'require "definitely_not_a_library"',
      "spec/b_ok_spec.rb" => 'RSpec.describe("b") { it("y") { } }'
    )
    out, status = lazy(dir, "--order", "defined")
    expect(out).to include("An error occurred while loading ./spec/a_broken_spec.rb")
    expect(out).to include("1 example, 0 failures, 1 error occurred outside of examples")
    expect(status).to eq(1)
  end

  it "fails the running example when a spec process dies" do
    dir = project(
      "spec/a_crash_spec.rb" => <<~RUBY,
        RSpec.describe("crash") do
          it("ok") { }
          it("dies") { Process.kill(:KILL, Process.pid); sleep 5 }
          it("never runs") { }
        end
      RUBY
      "spec/b_ok_spec.rb" => 'RSpec.describe("b") { it("y") { } }'
    )
    out, status = lazy(dir, "--order", "defined")
    expect(out).to include("LazyRspec::SpecFileCrashed")
    expect(out).to include("rspec ./spec/a_crash_spec.rb:3 # crash dies")
    expect(out).to include("3 examples, 1 failure")
    expect(status).to eq(1)
  end

  it "reports a file that calls exit once, as a load error" do
    dir = project("spec/a_exit_spec.rb" => "exit 3")
    out, status = lazy(dir)
    expect(out).to include("an `exit` / `raise SystemExit` occurred")
    expect(out).to include("1 error occurred outside of examples")
    expect(status).to eq(1)
  end

  it "reports failures in context hooks" do
    dir = project(
      "spec/a_spec.rb" => <<~RUBY
        RSpec.describe("ctx") do
          before(:context) { raise "before ctx" }
          it("a") { }
          it("b") { }
        end
      RUBY
    )
    out, status = lazy(dir)
    expect(out).to include("before ctx")
    expect(out).to include("2 examples, 2 failures")
    expect(status).to eq(1)
  end

  it "points cached results recorded elsewhere at this checkout" do
    require "lazy_rspec/session"
    frames = [
      [:example_started, { metadata: { absolute_file_path: "/ci/build/spec/a_spec.rb", line_number: 3 } }],
      [:example_finished, 1, { exception: { backtrace: ["/ci/build/lib/a.rb:1:in `x'", "/ci/build-tools/y.rb:2"] } }],
      [:message, "see /ci/build"]
    ]
    rebased = LazyRspec::Session.rebase(frames, "/ci/build", "/home/dev/app")

    expect(rebased[0][1][:metadata]).to eq(absolute_file_path: "/home/dev/app/spec/a_spec.rb", line_number: 3)
    expect(rebased[1][2][:exception][:backtrace])
      .to eq(["/home/dev/app/lib/a.rb:1:in `x'", "/ci/build-tools/y.rb:2"])
    expect(rebased[2][1]).to eq("see /home/dev/app")
    expect(LazyRspec::Session.rebase(frames, "/same", "/same")).to equal(frames)
  end

  it "hands --version to rspec" do
    out, status = lazy(mixed_project, "--version")
    expect(out).to include("rspec-core")
    expect(status).to eq(0)
  end
end
