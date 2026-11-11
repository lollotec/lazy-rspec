# frozen_string_literal: true

require "rspec/core"

module LazyRspec
  # Rebuilds enough of RSpec's example, group and exception objects from wire
  # data to drive the real reporter, and through it any formatter.
  module Replay
    # Base class for exceptions rebuilt in the parent. The original class may
    # not be loaded here, so each stand-in reports the original class name.
    class StandInError < StandardError
      class << self
        attr_accessor :original_name

        def name
          original_name || super
        end
        alias to_s name
        alias inspect name
      end

      attr_writer :original_cause

      def cause
        @original_cause
      end
    end

    module MultipleErrors
      include RSpec::Core::MultipleExceptionError::InterfaceTag

      attr_accessor :all_exceptions, :failures, :other_errors, :aggregation_metadata,
                    :aggregation_block_label, :summary, :exception_count_description
    end

    @error_classes = {}

    class << self
      def error_class(name, multiple)
        @error_classes[[name, multiple]] ||= Class.new(StandInError) do
          include MultipleErrors if multiple
          self.original_name = name
        end
      end

      def exception(data)
        return nil unless data

        error = error_class(data[:class_name], !data[:multiple].nil?).new(data[:message])
        error.set_backtrace(data[:backtrace]) if data[:backtrace]
        error.original_cause = exception(data[:cause])
        if (multi = data[:multiple])
          error.all_exceptions = multi[:all].map { |e| exception(e) }
          error.failures, error.other_errors =
            error.all_exceptions.partition { |e| e.class.name =~ /RSpec/ }
          error.aggregation_metadata = multi[:metadata]
          error.aggregation_block_label = multi[:block_label]
          error.summary = multi[:summary]
          error.exception_count_description = multi[:count_description]
        end
        error
      end
    end

    class Group
      attr_reader :description, :metadata, :id, :parent, :described_class

      def initialize(data, parent)
        @description = data[:description]
        @id = data[:id]
        @described_class = data[:described_class]
        @example_count = data[:example_count].to_i
        @parent = parent
        @metadata = data[:metadata].dup
        @metadata[:parent_example_group] = parent.metadata if parent
      end

      def parent_groups
        group = self
        groups = []
        while group
          groups << group
          group = group.parent
        end
        groups
      end

      def top_level?
        @parent.nil?
      end

      # The reporter only announces groups that have examples to run.
      def descendant_filtered_examples
        Array.new(@example_count)
      end

      def top_level_description
        parent_groups.last.description
      end

      def location
        @metadata[:location]
      end

      def file_path
        @metadata[:file_path]
      end

      def name
        "LazyRspec::Replay::Group(#{@description})"
      end
      alias to_s name
      alias inspect name
    end

    class Example
      attr_reader :description, :full_description, :location, :file_path, :id,
                  :location_rerun_argument, :metadata, :example_group, :execution_result

      def initialize(data, group)
        @example_group = group
        @id = data[:id]
        @location = data[:location]
        @file_path = data[:file_path]
        @location_rerun_argument = data[:location_rerun_argument]
        @execution_result = RSpec::Core::Example::ExecutionResult.new
        @metadata = data[:metadata].dup
        @metadata[:execution_result] = @execution_result
        @metadata[:example_group] = group.metadata if group
        @metadata[:shared_group_inclusion_backtrace] = data[:shared].map do |name, location|
          RSpec::Core::SharedExampleGroupInclusionStackFrame.new(name, location)
        end
        describe(data)
      end

      def finish(data)
        describe(data)
        result = @execution_result
        result.status = data[:status]
        result.run_time = data[:run_time]
        result.started_at = data[:started_at]
        result.finished_at = data[:finished_at]
        result.pending_message = data[:pending_message]
        result.pending_fixed = data[:pending_fixed]
        result.exception = Replay.exception(data[:exception])
        result.pending_exception = Replay.exception(data[:pending_exception])
      end

      def exception
        @execution_result.exception
      end

      def rerun_argument
        @location_rerun_argument
      end

      def pending
        @metadata[:pending]
      end

      def skip
        @metadata[:skip]
      end

      def pending?
        !!pending
      end

      def skipped?
        !!skip
      end

      def described_class
        @example_group&.described_class
      end

      def inspect
        "#<LazyRspec::Replay::Example #{@full_description.inspect}>"
      end
      alias inspect_output inspect

      private

      def describe(data)
        @description = data[:description]
        @full_description = data[:full_description]
        @metadata[:description] = @description
        @metadata[:full_description] = @full_description
      end
    end

    # Feeds frames from one spec file into a reporter.
    class Player
      def initialize(reporter)
        @reporter = reporter
        @groups = {}
        @examples = {}
      end

      def apply(frame)
        kind, a, b = frame
        case kind
        when :group_started
          group = @groups[a[:gid]] = Group.new(a, @groups[a[:parent]])
          @reporter.example_group_started(group)
        when :group_finished
          group = @groups.delete(a)
          @reporter.example_group_finished(group) if group
        when :example_started
          example = @examples[a[:eid]] = Example.new(a, @groups[a[:gid]])
          @reporter.example_started(example)
        when :example_finished
          example = @examples.delete(a)
          finish(example, b) if example
        when :message
          @reporter.message(a)
        when :deprecation
          @reporter.deprecation(a)
        when :non_example_exception
          @reporter.notify_non_example_exception(Replay.exception(a), b)
        end
      end

      # The child died mid-run. Fail whatever was still running so the
      # output stays well-formed. Returns false if nothing was open.
      def abort(error_data)
        return false if @examples.empty?

        now = RSpec::Core::Time.now
        @examples.keys.each do |eid|
          example = @examples.delete(eid)
          started = example.execution_result.started_at || now
          finish(example, {
            status: :failed, started_at: started, finished_at: now, run_time: (now - started).to_f,
            exception: error_data, description: example.description,
            full_description: example.full_description
          })
        end
        @groups.keys.reverse_each { |gid| @reporter.example_group_finished(@groups.delete(gid)) }
        true
      end

      private

      def finish(example, data)
        example.finish(data)
        @reporter.example_finished(example)
        case data[:status]
        when :passed then @reporter.example_passed(example)
        when :failed then @reporter.example_failed(example)
        when :pending then @reporter.example_pending(example)
        end
      end
    end
  end
end
