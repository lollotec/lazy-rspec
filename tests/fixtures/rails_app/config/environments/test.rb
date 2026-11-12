Rails.application.configure do
  config.enable_reloading = false
  # What `rails new` generates. lazy-rspec has to override it when CI is set.
  config.eager_load = ENV["CI"].present?
  config.consider_all_requests_local = true
  config.action_dispatch.show_exceptions = :rescuable
end
