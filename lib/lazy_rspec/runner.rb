# frozen_string_literal: true

require "rspec/core"
require "lazy_rspec"
require "lazy_rspec/child_reporter"
require "lazy_rspec/replay"
require "lazy_rspec/session"
require "lazy_rspec/rails"

module LazyRspec
  # Loads the spec helper once, then runs every spec file in its own forked
  # child. Children send their results back over a pipe and the parent feeds
  # them to RSpec's reporter, so formatters behave as they do under `rspec`.
  class Runner
    # Our own frames sit below every example and are noise in a backtrace.
    OWN_FRAMES = %r{/lib/lazy_rspec(/|\.rb)|/exe/lazy-rspec-runner}

    def initialize(err = $stderr, out = $stdout)
      @err = err
      @out = out
      @config = RSpec.configuration
      @world = RSpec.world
      @root = Dir.pwd
      @interrupted = false
      @session = Session.current
    end

    # Returns the process exit status.
    def run(argv)
      RSpec::Core::Runner.disable_autorun!
      options = RSpec::Core::ConfigurationOptions.new(argv)
      # --help, --version, --init and friends are not ours to reimplement.
      return RSpec::Core::Runner.run(argv, @err, @out) if options.options[:runner]

      configure(options)
      return @config.reporter.exit_early(exit_code(false)) if quitting?

      # Which files were selected is not an input to any one of them.
      LazyRspec.mark("root-pause")
      files = spec_files
      LazyRspec.mark("root-resume")
      cached = @session ? @session.plan(files.map { |f| relative(f) }, uncacheable_reason) : {}
      everything_cached = !files.empty? && files.all? { |f| cached.key?(relative(f)) }

      # With every result in hand there is nothing to boot the app for.
      preload unless everything_cached
      return @config.reporter.exit_early(exit_code(false)) if quitting?

      trap_interrupt
      passed = @config.reporter.report(0) do |reporter|
        with_suite_hooks_unless(everything_cached) do
          # Boot and before(:suite) hooks are done. Nothing this process
          # reads from now on can influence a spec file.
          LazyRspec.mark("prelude-end")
          results = []
          files.each do |file|
            break if quitting? || reporter.fail_fast_limit_met?

            frames = cached[relative(file)]
            results << (frames ? replay(frames, reporter) : run_file(file, reporter))
          end
          results.all?
        end
      end
      @interrupted ? 130 : exit_code(passed)
    end

    private

    def configure(options)
      @config.error_stream = @err
      @config.output_stream = @out if @config.output_stream == $stdout
      options.configure(@config)
      @config.backtrace_exclusion_patterns << OWN_FRAMES
      @explicit_files = !options.options[:files_or_directories_to_run].to_a.empty?
    end

    # Load the helper in the parent so its cost is paid once and its file
    # accesses land in the shared prelude instead of in every spec file.
    def preload
      names = if ENV.key?("LAZY_RSPEC_PRELOAD")
                ENV["LAZY_RSPEC_PRELOAD"].split(",").map(&:strip).reject(&:empty?)
              else
                %w[rails_helper spec_helper].select do |name|
                  File.file?(File.join(@config.default_path, "#{name}.rb"))
                end.first(1)
              end
      Rails.prepare if names.include?("rails_helper")
      @config.requires = names
      Rails.verify
      load_frameworks
    end

    # RSpec loads its expectation and mocking libraries when the first
    # example group is defined. Left alone, that would happen afresh in
    # every child; doing it here pays the cost once.
    def load_frameworks
      groups = RSpec::Core::ExampleGroup
      return unless groups.respond_to?(:ensure_example_groups_are_configured)

      groups.ensure_example_groups_are_configured
    end

    def spec_files
      # RSpec only falls back to the default path when invoked as `rspec`.
      if !@explicit_files && @config.files_to_run.empty?
        @config.files_or_directories_to_run = [@config.default_path]
      end
      files = @config.files_to_run
      # Touch the ordering so a random seed is reported, as `rspec` would.
      @world.ordered_example_groups
      if @config.ordering_registry.used_random_seed?
        files = files.sort.shuffle(random: Random.new(@config.seed))
      end
      files
    end

    def with_suite_hooks_unless(skip, &block)
      skip ? block.call : @config.with_suite_hooks(&block)
    end

    # Only a file that runs in full, for real, has a result worth keeping.
    def uncacheable_reason
      return "--dry-run" if @config.dry_run?
      return "example filters are active" unless unfiltered?

      nil
    end

    def unfiltered?
      manager = @config.filter_manager
      manager.inclusions.rules.empty? && manager.exclusions.rules.empty?
    end

    # Feed a cached result to the reporter. Only passing files are cached.
    def replay(frames, reporter)
      player = Replay::Player.new(reporter)
      frames.each { |frame| player.apply(frame) }
      true
    end

    def run_file(file, reporter)
      label = relative(file)
      flush_streams
      reader, writer = IO.pipe
      reader.binmode
      writer.binmode
      failures_before = reporter.failed_examples.size
      pid = Process.fork do
        reader.close
        run_child(file, label, writer, failures_before)
      end
      writer.close

      player = Replay::Player.new(reporter)
      frames = []
      success = cacheable = nil
      while (frame = Wire.read(reader))
        if frame[0] == :done
          success, cacheable = frame[1], frame[2]
          break
        end
        frames << frame
        player.apply(frame)
      end
      reader.close
      _, status = Process.wait2(pid)
      # The supervisor collects this when it handles the end marker.
      @session&.record(label, success && cacheable && status.success?, frames)
      LazyRspec.mark(:end, label)
      return success unless success.nil?

      report_crash(player, reporter, label, status)
      false
    end

    def run_child(file, label, writer, failures_before)
      code = 1
      reporter = nil
      begin
        trap("INT", "DEFAULT")
        LazyRspec.mark(:begin, label)
        reporter = ChildReporter.new(writer, @config, failures_before)
        # Anything that asks the configuration for its reporter, such as
        # load errors and deprecations, must reach the parent too.
        @config.instance_variable_set(:@reporter_buffer, reporter)
        # RSpec consults this set to build rerun commands.
        @config.loaded_spec_files << file
        @config.__send__(:load_file_handling_errors, :load, file)
        success = false
        unless quitting?
          success = @world.ordered_example_groups.map { |group| group.run(reporter) }.all?
        end
        complete = unfiltered? && !@config.dry_run? && !@world.wants_to_quit
        reporter.done(success && !reporter.non_example_failure, complete)
        code = 0
      rescue Exception # rubocop:disable Lint/RescueException
        # Includes `exit` and interrupts. If RSpec already reported the
        # problem, finish normally; otherwise the parent sees the missing
        # final frame and reports the file as crashed.
        reporter.done(false, false) if reporter&.non_example_failure
        code = 1
      ensure
        flush_streams
        # Skip at_exit handlers inherited from the parent; they belong to it.
        exit!(code)
      end
    end

    def report_crash(player, reporter, label, status)
      return if @interrupted

      error = {
        class_name: "LazyRspec::SpecFileCrashed",
        message: "The process running #{label} exited before it finished (#{status}).",
        backtrace: []
      }
      return if player.abort(error)

      reporter.notify_non_example_exception(
        Replay.exception(error), "An error occurred while running #{label}."
      )
    end

    def quitting?
      @world.wants_to_quit || @world.rspec_is_quitting
    end

    def exit_code(passed)
      if @world.non_example_failure
        error_code = @config.respond_to?(:error_exit_code) ? @config.error_exit_code : nil
        return error_code || @config.failure_exit_code
      end
      passed ? 0 : @config.failure_exit_code
    end

    def trap_interrupt
      trap("INT") do
        exit!(130) if @interrupted
        @interrupted = true
        @world.wants_to_quit = true
      end
    end

    def relative(file)
      file.start_with?("#{@root}/") ? file[(@root.length + 1)..] : file
    end

    def flush_streams
      [$stdout, $stderr, @out, @err].uniq.each do |io|
        io.flush
      rescue IOError, SystemCallError
        nil
      end
    end
  end
end
