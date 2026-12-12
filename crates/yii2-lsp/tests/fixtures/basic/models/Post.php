<?php

namespace app\models;

use yii\behaviors\TimestampBehavior;
use yii\db\ActiveRecord;

class Post extends ActiveRecord
{
    public static function tableName()
    {
        return '{{%post}}';
    }

    public function behaviors()
    {
        return [TimestampBehavior::class];
    }

    public function rules()
    {
        return [
            [['title', 'body'], 'required'],
            ['slug', 'string', 'max' => 128],
            ['titel', 'safe'],
        ];
    }

    public function attributeLabels()
    {
        return [
            'title' => 'Title',
            'author_id' => 'Author',
        ];
    }

    public function getAuthor()
    {
        return $this->hasOne(User::class, ['id' => 'author_id']);
    }
}
