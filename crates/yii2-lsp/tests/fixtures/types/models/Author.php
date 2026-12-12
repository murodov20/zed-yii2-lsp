<?php

namespace app\models;

use yii\db\ActiveRecord;

/**
 * An author of posts.
 */
class Author extends ActiveRecord
{
    public static function tableName()
    {
        return '{{%author}}';
    }
}
