<?php

namespace app\models;

use yii\db\ActiveRecord;

class Tag extends ActiveRecord
{
    public static function find(): TagQuery
    {
        return new TagQuery(static::class);
    }
}
