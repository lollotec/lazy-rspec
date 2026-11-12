class Post < ApplicationRecord
  has_many :comments, dependent: :destroy
  validates :title, presence: true

  def summary
    "#{title} (#{comments.size})"
  end
end
