require "rails_helper"

RSpec.describe Comment, type: :model do
  it "keeps its text" do
    expect(Comment.new(text: "hi").text).to eq("hi")
  end
end
