require "spec_helper"
ENV["RAILS_ENV"] = "test"
require_relative "../config/environment"
require "rspec/rails"

puts "BOOT eager_load=#{Rails.application.config.eager_load} bootsnap_disabled=#{ENV['DISABLE_BOOTSNAP']}"

FileUtils.mkdir_p(Rails.root.join("storage"))
ActiveRecord::Schema.verbose = false
load Rails.root.join("db/schema.rb")

RSpec.configure do |config|
  config.use_transactional_fixtures = true
  config.infer_spec_type_from_file_location!
end
